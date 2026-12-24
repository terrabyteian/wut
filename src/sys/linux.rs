//! Linux collector: everything comes from /proc and /sys.

use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use super::unix::{load, user_name};
use super::*;
use crate::fast::Map;
use crate::identity::{basename, describe, Raw};

/// A process keeps its pid and start time across `exec`, so an identity cached
/// forever can go stale.
const REIDENTIFY: Duration = Duration::from_secs(30);
/// Memory and disk of a process that is not using CPU are read this often.
const QUIET_EVERY: Duration = Duration::from_millis(500);
/// Inode of the machine's own pid namespace (PROC_PID_INIT_INO).
const INITIAL_PID_NAMESPACE: &str = "pid:[4026531836]";
const PF_KTHREAD: u64 = 0x0020_0000;

struct Known {
    comm: String,
    identity: Arc<Identity>,
    read_at: Instant,
    /// The first read can land between `fork` and `exec`, so it is repeated.
    confirmed: bool,
    usage: Usage,
    usage_at: Instant,
    seen: u64,
}

pub struct Collector {
    page: u64,
    home: String,
    known: Map<ProcKey, Known>,
    users: Map<u32, Arc<str>>,
    /// Block device or interface name → whether it is real hardware.
    drives: Map<String, bool>,
    links: Map<String, bool>,
    generation: u64,
    text: String,
}

impl Collector {
    pub fn new() -> Result<Self> {
        fs::metadata("/proc/stat").context("wut needs /proc")?;
        Ok(Collector {
            // SAFETY: sysconf has no preconditions.
            page: unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64,
            home: std::env::var("HOME").unwrap_or_default(),
            known: Map::default(),
            users: Map::default(),
            drives: Map::default(),
            links: Map::default(),
            generation: 0,
            text: String::new(),
        })
    }

    pub fn host(&self) -> Host {
        let namespace = fs::read_link("/proc/self/ns/pid").unwrap_or_default();
        Host {
            chip: chip(),
            clusters: clusters(Path::new("/sys/devices")),
            boot: SystemTime::UNIX_EPOCH + Duration::from_secs(boot_seconds()),
            is_root: unix::is_root(),
            // In a container /proc/stat covers the whole machine; with
            // `hidepid` other users' processes are missing. Either way, CPU
            // time without an owner says nothing about short-lived processes.
            sees_everything: namespace.as_os_str() == INITIAL_PID_NAMESPACE
                && Path::new("/proc/1/stat").exists(),
        }
    }

    pub fn sample(&mut self) -> Result<Sample> {
        let at = Instant::now();
        let stat = fs::read_to_string("/proc/stat").context("reading /proc/stat")?;
        let meminfo = fs::read_to_string("/proc/meminfo").context("reading /proc/meminfo")?;
        let psi = fs::read_to_string("/proc/pressure/memory").ok();
        Ok(Sample {
            at,
            cores: cores(&stat),
            procs: self.procs(at)?,
            coalitions: Vec::new(),
            memory: memory(&meminfo, psi.as_deref()),
            load: load(),
            disk: self.disk(),
            net: self.net(),
            gpu: gpu(),
            space: space(),
        })
    }

    fn procs(&mut self, now: Instant) -> Result<Vec<RawProc>> {
        self.generation += 1;
        let mut all = std::mem::take(&mut self.known);
        let mut out = Vec::with_capacity(all.len() + 16);
        for entry in fs::read_dir("/proc").context("reading /proc")?.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let mut text = std::mem::take(&mut self.text);
            // A process can exit at any point in here; then it is simply gone.
            let stat = read_into(&format!("/proc/{pid}/stat"), &mut text)
                .and_then(|()| Stat::parse(&text));
            if let Some(stat) = stat {
                let key = ProcKey {
                    pid,
                    start_us: stat.start_us(),
                };
                let known = all.entry(key);
                let known = known.or_insert_with(|| self.first_sight(key, &stat, now));
                self.refresh(known, key, &stat, now);
                out.push(RawProc {
                    key,
                    identity: known.identity.clone(),
                    usage: Some(known.usage),
                    coalition: None,
                });
            }
            self.text = text;
        }
        all.retain(|_, k| k.seen == self.generation);
        self.known = all;
        Ok(out)
    }

    fn first_sight(&mut self, key: ProcKey, stat: &Stat, now: Instant) -> Known {
        Known {
            comm: stat.comm.to_string(),
            identity: Arc::new(self.identity(key.pid, stat)),
            read_at: now,
            confirmed: false,
            usage: self.usage(key.pid, stat),
            usage_at: now,
            seen: self.generation,
        }
    }

    fn refresh(&mut self, known: &mut Known, key: ProcKey, stat: &Stat, now: Instant) {
        let returning = known.seen != self.generation;
        known.seen = self.generation;
        if !returning {
            return;
        }
        let same = known.comm == stat.comm;
        if !same || !known.confirmed || now - known.read_at >= REIDENTIFY {
            let spread = if known.confirmed {
                0
            } else {
                key.pid as u64 * 37 % 30_000
            };
            known.identity = Arc::new(self.identity(key.pid, stat));
            known.read_at = now
                .checked_sub(Duration::from_millis(spread))
                .unwrap_or(now);
            known.confirmed = same;
            known.comm = stat.comm.to_string();
        }
        let cpu_ns = stat.cpu_ns();
        let due = now - known.usage_at + Duration::from_millis(20) >= QUIET_EVERY;
        if cpu_ns != known.usage.cpu_ns || due {
            known.usage = self.usage(key.pid, stat);
            known.usage_at = now;
        }
    }

    fn usage(&self, pid: i32, stat: &Stat) -> Usage {
        // Resident minus shared: pages of libraries and shared buffers would
        // otherwise count once per process, and an app's total would be fiction.
        let private = fs::read_to_string(format!("/proc/{pid}/statm"))
            .ok()
            .and_then(|s| {
                let mut f = s.split_ascii_whitespace().skip(1).map(str::parse::<u64>);
                let (resident, shared) = (f.next()?.ok()?, f.next()?.ok()?);
                Some(resident.saturating_sub(shared) * self.page)
            });
        Usage {
            cpu_ns: stat.cpu_ns(),
            footprint: private.unwrap_or(0),
            // Only the owner and root may read this one.
            disk: fs::read_to_string(format!("/proc/{pid}/io"))
                .ok()
                .and_then(|s| process_io(&s)),
        }
    }

    fn identity(&mut self, pid: i32, stat: &Stat) -> Identity {
        let uid = fs::metadata(format!("/proc/{pid}")).map_or(0, |m| m.uid());
        let user = self
            .users
            .entry(uid)
            .or_insert_with(|| user_name(uid).into())
            .clone();
        if stat.flags & PF_KTHREAD != 0 {
            return Identity {
                group: "kernel threads".into(),
                name: stat.comm.into(),
                user,
                ppid: stat.ppid,
                ..Identity::default()
            };
        }
        let args: Vec<String> = fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_default()
            .split(|&b| b == 0)
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let args = &args[..args.len().saturating_sub(1)]; // after the last NUL
                                                          // The link is only readable for our own processes; a full path in
                                                          // argv[0] is the next best thing.
        let path = fs::read_link(format!("/proc/{pid}/exe"))
            .map(|p| {
                p.to_string_lossy()
                    .trim_end_matches(" (deleted)")
                    .to_string()
            })
            .ok()
            .or_else(|| {
                args.first()
                    .filter(|a| a.starts_with('/') && !a.starts_with("/proc/"))
                    .cloned()
            })
            .unwrap_or_default();
        // One binary that is many programs says nothing about which one it is.
        let program = Some(basename(&path))
            .filter(|p| !p.is_empty() && !["busybox", "toybox", "coreutils"].contains(p));
        let (group, name, detail) = describe(&Raw {
            comm: stat.comm,
            path: &path,
            args,
            responsible: None,
            program,
            home: &self.home,
        });
        Identity {
            group: group.into(),
            name: name.into(),
            detail: detail.into(),
            path,
            user,
            ppid: stat.ppid,
        }
    }

    fn disk(&mut self) -> Option<Flow> {
        let text = fs::read_to_string("/proc/diskstats").ok()?;
        diskstats(&text, |name| {
            // Loop, device-mapper, RAID and zram devices sit on top of real
            // ones, so counting them would count the same bytes twice.
            *self
                .drives
                .entry(name.to_string())
                .or_insert_with(|| Path::new("/sys/block").join(name).join("device").exists())
        })
    }

    fn net(&mut self) -> Option<Flow> {
        let text = fs::read_to_string("/proc/net/dev").ok()?;
        netdev(&text, |name| {
            *self.links.entry(name.to_string()).or_insert_with(|| {
                Path::new("/sys/class/net")
                    .join(name)
                    .join("device")
                    .exists()
            })
        })
    }
}

fn read_into(path: &str, text: &mut String) -> Option<()> {
    text.clear();
    fs::File::open(path).ok()?.read_to_string(text).ok()?;
    Some(())
}

/// The fields of /proc/<pid>/stat we use.
struct Stat<'a> {
    comm: &'a str,
    ppid: i32,
    flags: u64,
    /// User plus system time, in clock ticks.
    cpu: u64,
    /// Clock ticks after boot.
    start: u64,
}

impl<'a> Stat<'a> {
    fn parse(text: &'a str) -> Option<Self> {
        // The name can contain spaces and parentheses, so find its end from the right.
        let (open, close) = (text.find('(')?, text.rfind(')')?);
        let f: Vec<&str> = text.get(close + 2..)?.split_ascii_whitespace().collect();
        // f[0] is field 3 of proc(5).
        let n = |field: usize| f.get(field - 3)?.parse::<u64>().ok();
        Some(Stat {
            comm: text.get(open + 1..close)?,
            ppid: f.get(1)?.parse().ok()?,
            flags: n(9)?,
            cpu: n(14)? + n(15)?,
            start: n(22)?,
        })
    }
    fn cpu_ns(&self) -> u64 {
        self.cpu * (1_000_000_000 / ticks_per_second())
    }
    fn start_us(&self) -> u64 {
        boot_seconds() * 1_000_000 + self.start * (1_000_000 / ticks_per_second())
    }
}

fn ticks_per_second() -> u64 {
    static TICKS: OnceLock<u64> = OnceLock::new();
    // SAFETY: sysconf has no preconditions.
    *TICKS.get_or_init(|| unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64)
}

/// Read once: the kernel derives it from the clock, so it can change by a
/// second under us, and start times built on it identify processes.
fn boot_seconds() -> u64 {
    static BOOT: OnceLock<u64> = OnceLock::new();
    *BOOT.get_or_init(|| {
        let stat = fs::read_to_string("/proc/stat").unwrap_or_default();
        let line = stat.lines().find_map(|l| l.strip_prefix("btime "));
        line.and_then(|n| n.trim().parse().ok()).unwrap_or(0)
    })
}

/// When the process that has this pid now was started.
pub fn started(pid: i32) -> Option<u64> {
    let text = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    Some(Stat::parse(&text)?.start_us())
}

fn cores(stat: &str) -> Vec<Ticks> {
    let mut out = Vec::new();
    for line in stat.lines() {
        let mut f = line.split_ascii_whitespace();
        let Some(id) = f
            .next()
            .and_then(|n| n.strip_prefix("cpu")?.parse::<usize>().ok())
        else {
            continue;
        };
        // user nice system idle iowait irq softirq steal (guest is part of user)
        let t: Vec<u64> = f.take(8).map(|n| n.parse().unwrap_or(0)).collect();
        let at = |i: usize| t.get(i).copied().unwrap_or(0);
        let interrupts = at(5) + at(6);
        // Offline cores have no line; keep the index equal to the cpu id.
        out.resize(out.len().max(id + 1), Ticks::default());
        out[id] = Ticks {
            // Waiting for disk is idle, and stolen time was never ours to use.
            busy: at(0) + at(1) + at(2) + interrupts,
            total: t.iter().sum(),
            interrupts,
        };
    }
    out
}

/// `used` equals what `free` reports: total minus available.
fn memory(meminfo: &str, psi: Option<&str>) -> Memory {
    let get = |name: &str| {
        let line = meminfo
            .lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix(':'));
        line.and_then(|l| l.split_ascii_whitespace().next()?.parse::<u64>().ok())
            .unwrap_or(0)
            * 1024
    };
    let total = get("MemTotal");
    let used = total.saturating_sub(get("MemAvailable"));
    let kernel = (get("SUnreclaim") + get("KernelStack") + get("PageTables")).min(used);
    Memory {
        total,
        app: used - kernel,
        wired: kernel,
        compressed: 0,
        swap_used: get("SwapTotal").saturating_sub(get("SwapFree")),
        pressure: pressure(total - used, total, psi),
    }
}

/// How much time tasks lost waiting for memory says more than how full it is;
/// very little left is still worth a warning.
fn pressure(available: u64, total: u64, psi: Option<&str>) -> Pressure {
    let stalled = |kind: &str| {
        psi.and_then(|p| {
            let line = p.lines().find(|l| l.starts_with(kind))?;
            let avg10 = line
                .split_ascii_whitespace()
                .find_map(|w| w.strip_prefix("avg10="))?;
            avg10.parse::<f64>().ok()
        })
        .unwrap_or(0.0)
    };
    if stalled("full") >= 10.0 {
        Pressure::Critical
    } else if stalled("some") >= 10.0 || available < total / 20 {
        Pressure::Warning
    } else {
        Pressure::Normal
    }
}

fn process_io(io: &str) -> Option<Flow> {
    let get = |name: &str| {
        io.lines()
            .find_map(|l| l.strip_prefix(name)?.trim().parse::<u64>().ok())
    };
    Some(Flow {
        read: get("read_bytes:")?,
        written: get("write_bytes:")?,
    })
}

fn diskstats(text: &str, mut is_real: impl FnMut(&str) -> bool) -> Option<Flow> {
    let mut sum: Option<Flow> = None;
    for line in text.lines() {
        let f: Vec<&str> = line.split_ascii_whitespace().collect();
        // Sectors are 512 bytes here whatever the drive uses.
        let sectors = |i: usize| f.get(i).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0) * 512;
        if f.get(2).is_some_and(|name| is_real(name)) {
            let s = sum.get_or_insert_default();
            s.read += sectors(5);
            s.written += sectors(9);
        }
    }
    sum
}

/// Physical interfaces, or in a container (which has none) all but loopback.
fn netdev(text: &str, mut is_real: impl FnMut(&str) -> bool) -> Option<Flow> {
    let (mut real, mut any): (Option<Flow>, Option<Flow>) = (None, None);
    for line in text.lines() {
        let Some((name, numbers)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let f: Vec<u64> = numbers
            .split_ascii_whitespace()
            .map(|n| n.parse().unwrap_or(0))
            .collect();
        if name == "lo" || f.len() < 9 {
            continue;
        }
        let add = |to: &mut Option<Flow>| {
            let s = to.get_or_insert_default();
            s.read += f[0];
            s.written += f[8];
        };
        add(&mut any);
        if is_real(name) {
            add(&mut real);
        }
    }
    real.or(any)
}

/// AMD publishes its load in sysfs. NVIDIA and Intel need vendor libraries or
/// root, so there the line is left out.
fn gpu() -> Option<Gpu> {
    let number = |p: std::path::PathBuf| fs::read_to_string(p).ok()?.trim().parse::<u64>().ok();
    (0..4).find_map(|i| {
        let device = Path::new("/sys/class/drm").join(format!("card{i}/device"));
        Some(Gpu {
            busy: (number(device.join("gpu_busy_percent"))? as f64 / 100.0).min(1.0),
            memory: number(device.join("mem_info_vram_used")).unwrap_or(0),
        })
    })
}

fn space() -> Option<(u64, u64)> {
    // SAFETY: zeroed is valid for statvfs, the path is NUL-terminated.
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        (libc::statvfs(c"/".as_ptr(), &mut s) == 0).then(|| {
            // These fields are narrower on some architectures.
            #[allow(clippy::unnecessary_cast)]
            let unit = s.f_frsize as u64;
            (s.f_bavail * unit, s.f_blocks * unit)
        })
    }
}

fn chip() -> String {
    let info = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let field = |name: &str| {
        let line = info.lines().find(|l| l.starts_with(name))?;
        Some(line.split_once(':')?.1.trim().to_string())
    };
    // ARM boards name the machine instead of the processor.
    let board = || {
        let s = fs::read_to_string("/sys/firmware/devicetree/base/model").ok()?;
        Some(s.trim_end_matches('\0').trim().to_string())
    };
    field("model name")
        .or_else(board)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| std::env::consts::ARCH.to_string())
}

/// Fast and slow cores, where the machine has both. Intel lists them per
/// kind; ARM gives every core a relative capacity.
fn clusters(devices: &Path) -> Vec<Cluster> {
    let list = |p: &str| {
        fs::read_to_string(devices.join(p))
            .ok()
            .map(|s| parse_cpu_list(&s))
    };
    let named = |name: &str, cores| Cluster {
        name: name.into(),
        cores,
    };
    if let (Some(fast), Some(slow)) = (list("cpu_core/cpus"), list("cpu_atom/cpus")) {
        return vec![named("Performance", fast), named("Efficiency", slow)];
    }
    let online = list("system/cpu/online").unwrap_or_default();
    let mut by_capacity: Vec<(u64, Vec<usize>)> = Vec::new();
    for &id in &online {
        let path = devices.join(format!("system/cpu/cpu{id}/cpu_capacity"));
        let capacity = fs::read_to_string(path)
            .ok()
            .and_then(|s| s.trim().parse().ok());
        let capacity = capacity.unwrap_or(0);
        match by_capacity.iter_mut().find(|(c, _)| *c == capacity) {
            Some((_, cores)) => cores.push(id),
            None => by_capacity.push((capacity, vec![id])),
        }
    }
    by_capacity.sort_by_key(|(capacity, _)| std::cmp::Reverse(*capacity));
    let names: &[&str] = match by_capacity.len() {
        2 => &["Performance", "Efficiency"],
        3 => &["Prime", "Performance", "Efficiency"],
        _ => &[],
    };
    let name = |i: usize| names.get(i).copied().unwrap_or("");
    by_capacity
        .into_iter()
        .enumerate()
        .map(|(i, (_, cores))| named(name(i), cores))
        .collect()
}

/// `0-3,8,10-11`
fn parse_cpu_list(s: &str) -> Vec<usize> {
    s.trim()
        .split(',')
        .filter_map(|part| {
            let (a, b) = part.split_once('-').unwrap_or((part, part));
            Some(a.parse::<usize>().ok()?..=b.parse().ok()?)
        })
        .flatten()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_survives_names_with_spaces_and_parentheses() {
        let line = "42 (a) b (c) S 7 42 42 0 -1 2097152 1 2 3 4 150 50 9 9 20 0 1 0 12345 1 1";
        let s = Stat::parse(line).unwrap();
        assert_eq!((s.comm, s.ppid, s.cpu, s.start), ("a) b (c", 7, 200, 12345));
        assert!(s.flags & PF_KTHREAD != 0);
    }

    #[test]
    fn waiting_and_stolen_time_are_not_busy() {
        let c =
            cores("cpu  1 1 1 1\ncpu0 10 5 20 100 30 2 3 40 7 0\ncpu2 1 0 0 1 0 0 0 0\nintr 5\n");
        assert_eq!((c[0].busy, c[0].total, c[0].interrupts), (40, 210, 5));
        assert_eq!((c.len(), c[1].total, c[2].busy), (3, 0, 1));
    }

    #[test]
    fn memory_agrees_with_free() {
        let info = "MemTotal: 1000 kB\nMemFree: 100 kB\nMemAvailable: 600 kB\nSUnreclaim: 50 kB\nKernelStack: 10 kB\nPageTables: 40 kB\nSwapTotal: 10 kB\nSwapFree: 4 kB\n";
        let m = memory(info, None);
        assert_eq!(
            (m.used(), m.wired, m.swap_used),
            (400 << 10, 100 << 10, 6 << 10)
        );
        assert_eq!(m.available(), 600 << 10);
    }

    #[test]
    fn pressure_follows_stalls_first_and_fullness_second() {
        let psi = |some, full| {
            format!("some avg10={some} avg60=0 total=1\nfull avg10={full} avg60=0 total=1\n")
        };
        assert_eq!(pressure(50, 100, None), Pressure::Normal);
        assert_eq!(pressure(4, 100, None), Pressure::Warning);
        assert_eq!(
            pressure(50, 100, Some(&psi("12.5", "0.00"))),
            Pressure::Warning
        );
        assert_eq!(
            pressure(50, 100, Some(&psi("40.0", "15.0"))),
            Pressure::Critical
        );
    }

    #[test]
    fn stacked_devices_are_not_counted_twice() {
        let disks = "259 0 nvme0n1 1 0 10 0 1 0 20 0 0 0 0\n253 0 dm-0 1 0 10 0 1 0 20 0 0 0 0\n";
        let sum = diskstats(disks, |n| n == "nvme0n1");
        assert_eq!(
            sum,
            Some(Flow {
                read: 5120,
                written: 10240
            })
        );
        assert_eq!(diskstats(disks, |_| false), None);
        let net = "Inter-| x\n face |bytes\n  lo: 9 0 0 0 0 0 0 0 9 0\n eth0: 5 0 0 0 0 0 0 0 6 0\n tun0: 1 0 0 0 0 0 0 0 1 0\n";
        assert_eq!(
            netdev(net, |n| n == "eth0"),
            Some(Flow {
                read: 5,
                written: 6
            })
        );
        assert_eq!(
            netdev(net, |_| false),
            Some(Flow {
                read: 6,
                written: 7
            })
        );
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(parse_cpu_list("0-3,8,10-11\n"), [0, 1, 2, 3, 8, 10, 11]);
        assert!(parse_cpu_list("\n").is_empty());
    }

    #[test]
    fn a_busy_thread_reads_as_the_cpu_time_it_used() {
        let mut c = Collector::new().unwrap();
        assert!(!c.host().clusters.iter().any(|k| k.cores.is_empty()));
        let me = std::process::id() as i32;
        let cpu = |c: &mut Collector| {
            let s = c.sample().unwrap();
            let p = s.procs.into_iter().find(|p| p.key.pid == me).unwrap();
            assert_eq!(p.key.start_us, started(me).unwrap());
            assert!(p.usage.unwrap().footprint > 0);
            p.usage.unwrap().cpu_ns
        };
        let before = (cpu(&mut c), unix::own_cpu_ns());
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(400) {
            std::hint::black_box(0);
        }
        let ours = (cpu(&mut c) - before.0) as f64;
        let posix = (unix::own_cpu_ns() - before.1) as f64;
        // Clock ticks are 10 ms.
        assert!(
            (ours - posix).abs() < 5e7,
            "/proc says {ours} ns, getrusage says {posix} ns"
        );
    }
}
