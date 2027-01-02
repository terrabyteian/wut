//! Which volumes are mounted on Linux, how full they are, and how busy their drives.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use super::{DriveUse, Flow, Mount};
use crate::fast::Map;
use crate::identity::clean;

/// How often a volume is asked for its free space.
const ASK_EVERY: Duration = Duration::from_secs(2);
/// An answer older than this no longer counts: the volume has stopped answering.
const HOLDS: Duration = Duration::from_secs(8);

/// Bytes (free, total).
type Space = (u64, u64);
type Answer = (Arc<str>, Instant, Option<Space>);

/// One line of the table of mounts.
#[derive(PartialEq, Debug)]
struct Entry {
    /// As it is opened.
    at: Vec<u8>,
    device: String,
    listed: bool,
}

struct Volume {
    path: Arc<str>,
    listed: bool,
    /// What its drive goes by in /proc/diskstats.
    drive: Option<String>,
}

#[derive(Default)]
pub struct Mounts {
    /// The kernel says through this one when something is mounted or unmounted.
    table: Option<File>,
    volumes: Vec<Volume>,
    answers: Option<Receiver<Answer>>,
    space: Map<Arc<str>, (Instant, Option<Space>)>,
    /// Whoever asks the volumes stops when this is gone.
    asking: Arc<()>,
}

impl Mounts {
    /// `diskstats` is the text of that file.
    pub fn read(&mut self, now: Instant, diskstats: &str) -> Vec<Mount> {
        if self.has_changed() {
            self.list();
        }
        for (path, at, space) in self.answers.iter().flat_map(Receiver::try_iter) {
            self.space.insert(path, (at, space));
        }
        let use_of = drives(diskstats);
        let space = |v: &Volume| {
            let (at, space) = self.space.get(&v.path)?;
            space.filter(|_| now.saturating_duration_since(*at) < HOLDS)
        };
        let mounts = self.volumes.iter().map(|v| Mount {
            path: v.path.clone(),
            listed: v.listed,
            space: space(v),
            io: v.drive.as_deref().and_then(&use_of),
        });
        mounts.collect()
    }

    fn has_changed(&mut self) -> bool {
        let Some(table) = &self.table else {
            return true;
        };
        let mut p = libc::pollfd {
            fd: table.as_raw_fd(),
            events: libc::POLLPRI,
            revents: 0,
        };
        // SAFETY: one entry, and the pointer is to a local.
        unsafe { libc::poll(&mut p, 1, 0) > 0 }
    }

    fn list(&mut self) {
        // Opened anew: what has been said about a change is not said again.
        self.table = File::open("/proc/self/mounts").ok();
        let mut text = Vec::new();
        if let Some(table) = &mut self.table {
            let _ = table.read_to_end(&mut text);
        }
        let read = |path: &str| fs::read(path).unwrap_or_default();
        let entries = entries(&text, &read("/etc/fstab"), &read("/proc/filesystems"));

        self.asking = Arc::default(); // and with that, nobody asks any more
        let (tell, answers) = mpsc::channel();
        self.answers = Some(answers);
        self.volumes.clear();
        let mut local = Vec::new();
        for e in entries {
            let path: Arc<str> = clean(&String::from_utf8_lossy(&e.at)).into();
            let Ok(at) = CString::new(e.at) else {
                continue;
            };
            let ask = (path.clone(), at);
            // What is on the network or provided by a program can answer late or never.
            // It must not keep the others waiting.
            if e.device.starts_with("/dev/") {
                local.push(ask);
            } else {
                watch(vec![ask], tell.clone(), Arc::downgrade(&self.asking));
            }
            self.volumes.push(Volume {
                path,
                listed: e.listed,
                drive: drive(&e.device),
            });
        }
        if !local.is_empty() {
            watch(local, tell, Arc::downgrade(&self.asking));
        }
        let volumes = &self.volumes;
        self.space
            .retain(|p, _| volumes.iter().any(|v| v.path == *p));
    }
}

/// Asks volumes for their space on a thread of its own, for as long as anybody cares.
fn watch(whom: Vec<(Arc<str>, CString)>, tell: Sender<Answer>, asked: Weak<()>) {
    std::thread::spawn(move || {
        while asked.strong_count() > 0 {
            for (path, at) in &whom {
                let answer = super::linux::ask_for_space(at).ok().flatten();
                if tell.send((path.clone(), Instant::now(), answer)).is_err() {
                    return;
                }
            }
            std::thread::sleep(ASK_EVERY);
        }
    });
}

/// What `/dev/mapper/root` or a link in `/dev/disk` really is: `dm-0`, `nvme0n1p2`.
fn drive(device: &str) -> Option<String> {
    let real = fs::canonicalize(Path::new(device).is_absolute().then_some(device)?).ok()?;
    Some(real.file_name()?.to_str()?.to_string())
}

/// What is mounted from a real device, or is in /etc/fstab. A place that is mounted over
/// is listed once.
fn entries(mounts: &[u8], fstab: &[u8], filesystems: &[u8]) -> Vec<Entry> {
    let (fstab, filesystems) = (
        String::from_utf8_lossy(fstab),
        String::from_utf8_lossy(filesystems),
    );
    let listed: Vec<Vec<u8>> = fstab
        .lines()
        .filter(|l| !l.trim_start().starts_with('#'))
        .filter_map(|l| l.split_ascii_whitespace().nth(1))
        .filter(|at| !["none", "swap"].contains(at))
        .map(|at| unescape(at.as_bytes()))
        .collect();
    // "nodev" is for those that are not on a drive.
    let on_drives = filesystems.lines().filter(|l| !l.starts_with("nodev"));
    let mut real: Vec<&str> = on_drives.map(str::trim).collect();
    real.retain(|t| *t != "squashfs"); // a program in a file, and always full
    real.extend(["zfs", "fuseblk"]);

    let mut out: Vec<Entry> = Vec::new();
    for line in mounts.split(|&b| b == b'\n') {
        let mut f = line.split(|&b| b == b' ');
        let (Some(device), Some(at), Some(kind)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        let at = unescape(at);
        let is_listed = listed.contains(&at);
        let is_real = std::str::from_utf8(kind).is_ok_and(|k| real.contains(&k));
        if (is_listed || is_real) && !out.iter().any(|e| e.at == at) {
            out.push(Entry {
                at,
                device: String::from_utf8_lossy(&unescape(device)).into_owned(),
                listed: is_listed,
            });
        }
    }
    out
}

/// Spaces and the like are written as `\040`.
fn unescape(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut rest = s;
    while let Some((&b, more)) = rest.split_first() {
        let code = more.first_chunk::<3>().filter(|_| b == b'\\');
        let code = code.and_then(|c| u8::from_str_radix(std::str::from_utf8(c).ok()?, 8).ok());
        out.push(code.unwrap_or(b));
        rest = if code.is_some() { &more[3..] } else { more };
    }
    out
}

/// Finds a drive or partition in the text of /proc/diskstats.
fn drives(diskstats: &str) -> impl Fn(&str) -> Option<DriveUse> + '_ {
    |name| {
        let mut lines = diskstats.lines();
        lines.find_map(|line| {
            let mut f = line.split_ascii_whitespace().skip(2);
            if f.next()? != name {
                return None;
            }
            // From the fourth field on.
            let n: Vec<u64> = f.map_while(|n| n.parse().ok()).collect();
            Some(DriveUse {
                flow: Flow {
                    // Sectors are 512 bytes here whatever the drive uses.
                    read: n.get(2)? * 512,
                    written: n.get(6)? * 512,
                },
                busy_ms: *n.get(9)?,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &[u8] = b"\
proc /proc proc rw,nosuid 0 0
/dev/mapper/root / btrfs rw,subvol=/@ 0 0
tmpfs /tmp tmpfs rw 0 0
/dev/mapper/root /home btrfs rw,subvol=/@home 0 0
/dev/sdb1 /run/media/me/My\\040Stick ext4 rw 0 0
server:/share /srv/share nfs4 rw 0 0
server:/other /srv/other nfs4 rw 0 0
/dev/loop3 /snap/core/1 squashfs ro 0 0
/dev/sdc1 /home ext4 rw 0 0
";
    const FSTAB: &[u8] = b"\
# / was on here
UUID=5600 / btrfs subvol=@ 0 0
UUID=5601 none swap sw 0 0
server:/share  /srv/share\tnfs4 defaults 0 0
";
    const FILESYSTEMS: &[u8] =
        b"nodev\tproc\nnodev\ttmpfs\nnodev\tnfs4\n\tbtrfs\n\text4\n\tsquashfs\n";

    #[test]
    fn real_volumes_are_listed_and_those_of_fstab_marked() {
        let all = entries(MOUNTS, FSTAB, FILESYSTEMS);
        let is = |at: &[u8], device: &str, listed| Entry {
            at: at.to_vec(),
            device: device.into(),
            listed,
        };
        assert_eq!(
            all,
            [
                is(b"/", "/dev/mapper/root", true),
                is(b"/home", "/dev/mapper/root", false),
                is(b"/run/media/me/My Stick", "/dev/sdb1", false),
                is(b"/srv/share", "server:/share", true),
            ]
        );
    }

    #[test]
    fn only_what_is_an_escape_is_taken_for_one() {
        assert_eq!(unescape(b"a\\040b\\134"), b"a b\\");
        assert_eq!(unescape(b"a\\9zz\\04"), b"a\\9zz\\04");
    }

    #[test]
    fn a_partition_has_its_own_figures() {
        let text = "\
 259       0 nvme0n1 100 0 2000 55 300 0 4000 70 0 900 125 0 0 0 0
 259       1 nvme0n1p1 10 0 20 5 30 0 40 7 0 90 12 0 0 0 0
   8       0 short 1 2
";
        let find = drives(text);
        let of = |read: u64, written: u64, busy_ms| DriveUse {
            flow: Flow {
                read: read * 512,
                written: written * 512,
            },
            busy_ms,
        };
        assert_eq!(find("nvme0n1"), Some(of(2000, 4000, 900)));
        assert_eq!(find("nvme0n1p1"), Some(of(20, 40, 90)));
        assert_eq!(find("short"), None);
        assert_eq!(find("sda"), None);
    }

    /// Whatever is mounted here, `/` answers if it is on a drive.
    #[test]
    fn volumes_answer_and_are_not_listed_twice() {
        let mut m = Mounts::default();
        let stats = fs::read_to_string("/proc/diskstats").unwrap_or_default();
        let first = m.read(Instant::now(), &stats);
        let end = Instant::now() + Duration::from_secs(5);
        let local = |all: &[Mount]| all.iter().all(|m| m.space.is_some());
        let mut now = first.clone();
        while !local(&now) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
            now = m.read(Instant::now(), &stats);
        }
        assert_eq!(now.len(), first.len());
        for (i, a) in now.iter().enumerate() {
            assert!(now[..i].iter().all(|b| b.path != a.path));
            if let Some((free, total)) = a.space {
                assert!(free <= total, "{a:?}");
            }
        }
    }
}
