//! Whom a graphics card works for, on Linux. The kernel keeps an account per opened
//! card, and shows it to whoever may see the files a process has open. Drivers agree
//! on the format (Documentation/gpu/drm-usage-stats.rst), but not all keep one: this
//! is about AMD, Intel with the i915 driver, and the Raspberry Pi. NVIDIA's own
//! driver has another way, see `nvml`.

use std::fs;
use std::path::Path;

use super::linux::Files;
use crate::fast::{Map, Nanos, SEC};

/// Those that say for how long each of their engines worked.
const DRIVERS: [&str; 3] = ["amdgpu", "i915", "v3d"];
/// A process that opens a card later is found after this long. Looking through all
/// its files costs far more than reading the few that matter.
const SCAN_EVERY: Nanos = 2 * SEC;

#[derive(Default)]
pub struct Drm {
    /// Some card here keeps accounts.
    pub tells: bool,
    /// As of the last sample. A process can open a card several times, and several
    /// processes can share what one of them opened.
    clients: Map<String, Account>,
    sample: u64,
}

struct Account {
    engines: Map<String, Nanos>,
    seen: u64,
}

/// The cards that one process has open.
#[derive(Default)]
pub struct Opened {
    files: Vec<i32>,
    /// When they were looked for, and what CPU time the process had used by then.
    scanned: Option<(Nanos, Nanos)>,
    readable: bool,
    /// Nothing about them was kept from us.
    pub told: bool,
}

fn is_card(file: impl AsRef<Path>) -> bool {
    fs::read_link(file).is_ok_and(|to| to.starts_with("/dev/dri"))
}

/// What a file of /proc/<pid>/fdinfo says, if it is that of a card.
struct Info<'a> {
    client: String,
    /// Names, and nanoseconds of work.
    engines: Vec<(&'a str, Nanos)>,
    /// It has no account to show, though it may have worked.
    silent: bool,
}

fn parse(text: &str) -> Option<Info<'_>> {
    let lines = || {
        let pairs = text.lines().filter_map(|l| l.split_once(':'));
        pairs.map(|(key, value)| (key, value.trim()))
    };
    let get = |name: &str| lines().find(|(key, _)| *key == name).map(|(_, v)| v);
    let (driver, id) = (get("drm-driver")?, get("drm-client-id")?);
    let mut engines: Vec<(&str, Nanos)> = Vec::new();
    for (key, value) in lines() {
        let Some(name) = key.strip_prefix("drm-engine-") else {
            continue;
        };
        if let Some(ns) = value.strip_suffix(" ns").and_then(|n| n.parse().ok()) {
            engines.push((name, ns));
        }
    }
    // Several of a kind are one engine here, that is busy if all of them are.
    for (name, ns) in &mut engines {
        let count = get(&format!("drm-engine-capacity-{name}"));
        *ns /= count.and_then(|n| n.parse().ok()).unwrap_or(1).max(1);
    }
    let in_cycles = lines().any(|(key, _)| key.starts_with("drm-cycles-"));
    Some(Info {
        client: format!("{} {id}", get("drm-pdev").unwrap_or_default()),
        // AMD leaves out engines that have not done anything yet. Others without any
        // only drive a display.
        silent: engines.is_empty() && (driver == "i915" || in_cycles),
        engines,
    })
}

impl Drm {
    pub fn open(sys: &Path) -> Self {
        let cards = fs::read_dir(sys.join("class/drm"));
        let tells = cards.into_iter().flatten().flatten().any(|card| {
            let driver = fs::read_link(card.path().join("device/driver"));
            driver.is_ok_and(|d| DRIVERS.iter().any(|known| d.ends_with(known)))
        });
        Drm {
            tells,
            ..Drm::default()
        }
    }

    /// Starts a sample.
    pub fn begin(&mut self) {
        // One that was closed is forgotten a sample later.
        let last = self.sample;
        self.clients.retain(|_, a| a.seen == last);
        self.sample += 1;
    }

    /// For how long a card has worked for a process since the last sample. `cpu` is
    /// what that has used: without any, it cannot have opened another card.
    pub(super) fn work(
        &mut self,
        pid: i32,
        opened: &mut Opened,
        files: &mut Files,
        cpu: Nanos,
        now: Nanos,
    ) -> Nanos {
        let due = |(at, then)| now - at >= SCAN_EVERY && then != cpu;
        if opened.scanned.is_none_or(due) {
            opened.scan(pid);
            opened.scanned = Some((now, cpu));
        }
        let (mut worked, mut text) = (0, Vec::new());
        let mut told = true;
        opened.files.retain(|file| {
            let name = format!("fdinfo/{file}");
            match files.read_of(pid, &name, &mut text).and_then(parse) {
                Some(info) if info.silent => told = false,
                Some(info) => worked += self.count(&info),
                None if is_card(format!("/proc/{pid}/fd/{file}")) => told = false,
                None => return false, // closed
            }
            true
        });
        opened.told = opened.readable && told;
        worked
    }

    /// The engines of a card work side by side. The busiest one says how busy the
    /// card was, or decoding a film while showing it would take more than all of it.
    fn count(&mut self, info: &Info) -> Nanos {
        let Some(account) = self.clients.get_mut(&info.client) else {
            // It can have been open for a while, so what it did is not news.
            let engines = info.engines.iter().map(|(n, ns)| (n.to_string(), *ns));
            let account = Account {
                engines: engines.collect(),
                seen: self.sample,
            };
            self.clients.insert(info.client.clone(), account);
            return 0;
        };
        account.seen = self.sample;
        let mut most = 0;
        for (name, ns) in &info.engines {
            match account.engines.get_mut(*name) {
                // They can go back a little, and then catch up again.
                Some(last) => {
                    most = most.max(ns.saturating_sub(*last));
                    *last = (*last).max(*ns);
                }
                None => {
                    most = most.max(*ns);
                    account.engines.insert(name.to_string(), *ns);
                }
            }
        }
        most
    }
}

impl Opened {
    fn scan(&mut self, pid: i32) {
        self.files.clear();
        // Only the owner and root may look.
        let all = fs::read_dir(format!("/proc/{pid}/fd"));
        self.readable = all.is_ok();
        for file in all.into_iter().flatten().flatten() {
            if is_card(file.path()) {
                let number = file.file_name();
                self.files
                    .extend(number.to_str().and_then(|n| n.parse::<i32>().ok()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u32, lines: &str) -> String {
        format!("pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t{id}\ndrm-pdev:\t0000:0b:00.0\n{lines}")
    }

    #[test]
    fn the_busiest_engine_counts_and_the_past_does_not() {
        let mut d = Drm::default();
        let mut at = |id, lines: &str| {
            d.begin();
            d.count(&parse(&info(id, lines)).unwrap())
        };
        assert_eq!(at(7, "drm-engine-gfx:\t9000 ns\n"), 0);
        // One that did nothing before is not listed before.
        let both = "drm-engine-gfx:\t9100 ns\ndrm-engine-dec:\t300 ns\n";
        assert_eq!(at(7, both), 300);
        assert_eq!(at(7, "drm-engine-gfx:\t9050 ns\n"), 0);
        assert_eq!(at(7, "drm-engine-gfx:\t9150 ns\n"), 50);
        assert_eq!(at(8, "drm-engine-gfx:\t5000 ns\n"), 0);
        // Gone for a sample, so it could be another one by now.
        assert_eq!(at(7, "drm-engine-gfx:\t9900 ns\n"), 0);
    }

    #[test]
    fn what_is_opened_twice_is_counted_once() {
        let mut d = Drm::default();
        let mut twice = |ns: u32| {
            let text = info(7, &format!("drm-engine-gfx:\t{ns} ns\n"));
            d.begin();
            [(); 2].map(|_| d.count(&parse(&text).unwrap()))
        };
        assert_eq!((twice(100), twice(150)), ([0, 0], [50, 0]));
    }

    #[test]
    fn engines_come_in_groups() {
        let text = info(
            1,
            "drm-engine-video: \t600 ns\ndrm-engine-capacity-video:\t2\n",
        );
        assert_eq!(parse(&text).unwrap().engines, [("video", 300)]);
    }

    #[test]
    fn a_card_without_an_account_is_not_an_idle_one() {
        let silent = |driver: &str, more: &str| {
            let text = format!("drm-driver:\t{driver}\ndrm-client-id:\t1\n{more}");
            parse(&text).unwrap().silent
        };
        assert!(parse("pos:\t0\nflags:\t02\n").is_none());
        assert!(silent("i915", ""));
        assert!(silent("xe", "drm-cycles-rcs:\t5\n"));
        assert!(!silent("i915", "drm-engine-render:\t0 ns\n"));
        assert!(!silent("amdgpu", ""));
        assert!(!silent("vc4", ""));
    }

    /// Of a process that has a card open, but where the kernel says nothing about it.
    #[test]
    fn whose_files_cannot_be_read_is_unknown() {
        let (mut d, mut files) = (Drm::default(), Files::default());
        let mut told = |pid| {
            let mut opened = Opened::default();
            assert_eq!(d.work(pid, &mut opened, &mut files, 0, SEC), 0);
            opened.told
        };
        assert!(told(std::process::id() as i32));
        assert!(!told(-1));
    }

    #[test]
    fn cards_are_known_by_their_drivers() {
        let root = std::env::temp_dir().join(format!("wut-drm-{}", std::process::id()));
        let card = root.join("class/drm/card0/device");
        fs::create_dir_all(&card).unwrap();
        let tells = |driver: &str| {
            let link = card.join("driver");
            let _ = fs::remove_file(&link);
            std::os::unix::fs::symlink(Path::new("/bus/pci/drivers").join(driver), &link).unwrap();
            Drm::open(&root).tells
        };
        let all = [tells("amdgpu"), tells("nvidia")];
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(all, [true, false]);
        assert!(!Drm::open(Path::new("/nonexistent")).tells);
    }
}
