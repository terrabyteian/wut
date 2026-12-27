//! Linux collector: everything comes from /proc and /sys.

use std::borrow::Cow;
use std::ffi::{CStr, CString};
use std::fmt::Write;
use std::fs;
use std::io::{Error, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use super::drm::{Drm, Opened};
use super::inherit::{settle, Account, Tally};
use super::nvml::Nvml;
use super::quiet::{Quiet, Reading};
use super::unix::{load, user_name};
use super::*;
use crate::fast::{Clock, Map, Nanos, MS, SEC};
use crate::identity::{basename, clean, describe, place, Raw};

/// A process keeps its pid and start time across `exec`, so an identity cached
/// forever can go stale.
const REIDENTIFY: Nanos = 60 * SEC;
/// Inode of the machine's own pid namespace (PROC_PID_INIT_INO).
const INITIAL_PID_NAMESPACE: &str = "pid:[4026531836]";
/// How often the volume with the home directory is asked for its free space.
const SPACE_EVERY: Duration = Duration::from_secs(2);
/// An answer older than this no longer counts: the volume has stopped answering.
const SPACE_HOLDS: Duration = Duration::from_secs(6);
const PF_KTHREAD: u64 = 0x0020_0000;
/// The main thread is on its way out or gone. Others can still be running.
const PF_EXITING: u64 = 0x4;

struct Known {
    key: ProcKey,
    comm: String,
    /// As in `Stat`.
    stack: u64,
    identity: Arc<Identity>,
    read_at: Nanos,
    /// The first read can land between `fork` and `exec`, so it is repeated.
    confirmed: bool,
    ended: bool,
    /// The disk use in here is its own, without that of children it has collected.
    usage: Option<Reading<Usage>>,
    io: Account,
    cards: Opened,
    /// What the cards have done for it since we first saw it.
    gpu_ns: u64,
    seen: u64,
    /// Where it is in the list of the sample it was last seen in.
    row: usize,
}

impl Known {
    fn io(&mut self) -> &mut Account {
        &mut self.io
    }
}

pub struct Collector {
    page: u64,
    home: String,
    space: Space,
    known: Map<i32, Known>,
    /// Who was there in the last sample and is not in this one.
    gone: Map<i32, Account>,
    users: Map<u32, Arc<str>>,
    /// Block device or interface name → whether it is real hardware.
    drives: Map<String, bool>,
    links: Map<String, bool>,
    nvidia: Option<Nvml>,
    /// Whether that one says whom it works for.
    nvidia_tells: bool,
    drm: Drm,
    /// The graphics card that publishes its load, if any.
    gpu: Option<PathBuf>,
    generation: u64,
    clock: Clock,
    quiet: Quiet,
    files: Files,
}

impl Collector {
    pub fn new() -> Result<Self> {
        fs::metadata("/proc/stat").context("wut needs /proc")?;
        let mut nvidia = Nvml::open();
        let home = std::env::var("HOME").unwrap_or_default();
        Ok(Collector {
            // SAFETY: sysconf has no preconditions.
            page: unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64,
            space: Space::watch(home.clone()),
            home,
            known: Map::default(),
            gone: Map::default(),
            users: Map::default(),
            drives: Map::default(),
            links: Map::default(),
            gpu: (0..4)
                .map(|i| PathBuf::from(format!("/sys/class/drm/card{i}/device")))
                .filter_map(|device| Some((gpu(&device)?.memory_total, device)))
                // Not the one inside the processor, if there is another.
                .min_by_key(|(memory, _)| std::cmp::Reverse(*memory))
                .map(|(_, device)| device),
            nvidia_tells: nvidia.as_mut().is_some_and(|n| n.work(|_, _| {})),
            nvidia,
            drm: Drm::open(Path::new("/sys")),
            generation: 0,
            clock: Clock::start(),
            quiet: Quiet::default(),
            files: Files::default(),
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
            tells_gpu_use: self.nvidia_tells || self.drm.tells,
        }
    }

    pub fn sample(&mut self) -> Result<Sample> {
        let at = Instant::now();
        let mut files = std::mem::take(&mut self.files);
        let cores = cores(files.read(c"/proc/stat").context("reading /proc/stat")?);
        let procs = self.procs(&cores, &mut files)?;
        let psi = files.read(c"/proc/pressure/memory").map(str::to_string);
        let meminfo = files.read(c"/proc/meminfo");
        let memory = memory(meminfo.context("reading /proc/meminfo")?, psi.as_deref());
        let sample = Sample {
            at,
            cores,
            procs,
            memory,
            load: load(),
            disk: files.read(c"/proc/diskstats").and_then(|t| self.disk(t)),
            net: files.read(c"/proc/net/dev").and_then(|t| self.net(t)),
            gpu: match &self.nvidia {
                Some(card) => card.gpu(),
                None => self.gpu.as_deref().and_then(gpu),
            },
            // Only root would see all of it, and the drivers' figures are good.
            gpu_ns: None,
            space: self.space.at(at),
        };
        self.files = files;
        Ok(sample)
    }

    fn procs(&mut self, cores: &[Ticks], files: &mut Files) -> Result<Vec<RawProc>> {
        let now = self.clock.now();
        let mut quiet = self.quiet;
        let worked: u64 = cores.iter().map(|c| c.busy - c.interrupts).sum();
        quiet.begin(now, worked * tick_ns());
        self.generation += 1;
        let mut all = std::mem::take(&mut self.known);
        let mut out = Vec::with_capacity(all.len() + 16);
        let mut drm = std::mem::take(&mut self.drm);
        drm.begin();
        let mut nvidia: Map<i32, u64> = Map::default();
        if let Some(cards) = self.nvidia.as_mut().filter(|_| self.nvidia_tells) {
            cards.work(|pid, ns| *nvidia.entry(pid).or_default() += ns);
        }
        for entry in fs::read_dir("/proc").context("reading /proc")?.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else {
                continue;
            };
            // A process can exit at any point in here; then it is simply gone.
            // A pid cannot come round to another process between two sweeps.
            let usage = match all.get(&pid).filter(|k| k.confirmed) {
                Some(k) => quiet.wait(&k.usage),
                None => None,
            };
            let usage = usage.or_else(|| self.look(pid, &mut all, &mut quiet, files, now));
            let (Some(usage), Some(known)) = (usage, all.get_mut(&pid)) else {
                continue;
            };
            known.seen = self.generation;
            known.row = out.len();
            let fresh = known.usage.as_ref().is_some_and(|r| quiet.is_fresh(r));
            if drm.tells {
                known.gpu_ns += drm.work(pid, &mut known.cards, files, usage.cpu_ns, now);
            }
            known.gpu_ns += nvidia.get(&pid).copied().unwrap_or(0);
            let told = if drm.tells {
                // If its files are not ours to see, there can still be a card that
                // has named it.
                known.cards.told || known.gpu_ns > 0
            } else {
                self.nvidia_tells
            };
            out.push(RawProc {
                key: known.key,
                identity: known.identity.clone(),
                usage: Some(usage),
                fresh,
                ended: known.ended,
                service_disk: None,
                gpu_ns: told.then_some(known.gpu_ns),
            });
        }
        all.retain(|pid, k| {
            let here = k.seen == self.generation;
            if !here {
                self.gone.insert(*pid, std::mem::take(&mut k.io));
            }
            here
        });
        settle(
            &mut all,
            &self.gone,
            self.generation,
            Known::io,
            |k, own| {
                if let Some(last) = &mut k.usage {
                    last.value.disk = Some(own);
                    out[k.row].usage = Some(last.value);
                }
            },
        );
        self.gone.clear();
        self.known = all;
        self.drm = drm;
        self.quiet = quiet;
        Ok(out)
    }

    /// Reads one process, and who it is if that is due.
    fn look(
        &mut self,
        pid: i32,
        all: &mut Map<i32, Known>,
        quiet: &mut Quiet,
        files: &mut Files,
        now: Nanos,
    ) -> Option<Usage> {
        let mut text = std::mem::take(&mut files.stat);
        let found = files.bytes_of(pid, "stat", &mut text);
        let found = found.and_then(Stat::parse);
        let usage = found.map(|stat| {
            let key = ProcKey {
                pid,
                start_us: stat.start_us(),
            };
            let known = all.get_mut(&pid).filter(|k| k.key == key);
            let (known, same) = match known {
                Some(known) => {
                    let moved = stat.stack != 0 && known.stack != stat.stack;
                    let same = known.comm == stat.comm && !moved;
                    if !same || !known.confirmed || now - known.read_at >= REIDENTIFY {
                        // Once per process, so the first batch does not stay in
                        // step and land on a single sample every time.
                        let ahead = if known.confirmed {
                            0
                        } else {
                            pid as u64 * 37 * MS % REIDENTIFY
                        };
                        known.identity = Arc::new(self.identity(pid, &stat));
                        known.read_at = now - ahead;
                        known.confirmed = same;
                        known.comm = stat.comm.to_string();
                        known.stack = stat.stack;
                    }
                    (known, same)
                }
                None => {
                    let known = Known {
                        key,
                        comm: stat.comm.to_string(),
                        stack: stat.stack,
                        identity: Arc::new(self.identity(pid, &stat)),
                        read_at: now,
                        confirmed: false,
                        ended: false,
                        usage: None,
                        io: Account::new(key.start_us),
                        cards: Opened::default(),
                        gpu_ns: 0,
                        seen: 0,
                        row: 0,
                    };
                    if let Some(last) = all.remove(&pid) {
                        self.gone.insert(pid, last.io);
                    }
                    let slot = all.entry(pid).insert_entry(known);
                    (slot.into_mut(), false)
                }
            };
            known.ended = stat.ended();
            (known.io.parent, known.io.faults) = (stat.ppid, stat.faults);
            let cpu_ns = stat.cpu_ns();
            // Memory and disk hardly change without any CPU use.
            let last = known.usage.as_ref().map(|r| r.value);
            let usage = match last {
                Some(last) if same && last.cpu_ns == cpu_ns && !quiet.sweeping() => last,
                _ => {
                    let mut usage = self.usage(pid, cpu_ns, files);
                    usage.disk = usage.disk.map(|disk| {
                        let faults = stat.collected_faults;
                        known.io.read(Tally { disk, faults }, self.generation)
                    });
                    usage
                }
            };
            quiet.note(&mut known.usage, |u| u.cpu_ns, usage);
            usage
        });
        files.stat = text;
        usage
    }

    fn usage(&self, pid: i32, cpu_ns: u64, files: &mut Files) -> Usage {
        let mut text = std::mem::take(&mut files.other);
        // Resident minus shared: pages of libraries and shared buffers would
        // otherwise count once per process, and an app's total would be fiction.
        let private = files.read_of(pid, "statm", &mut text).and_then(|s| {
            let mut f = s.split_ascii_whitespace().skip(1).map(str::parse::<u64>);
            let (resident, shared) = (f.next()?.ok()?, f.next()?.ok()?);
            Some(resident.saturating_sub(shared) * self.page)
        });
        let usage = Usage {
            cpu_ns,
            footprint: private.unwrap_or(0),
            // Only the owner and root may read this one.
            disk: files.read_of(pid, "io", &mut text).and_then(process_io),
        };
        files.other = text;
        usage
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
                name: clean(&stat.comm).into(),
                user,
                ppid: stat.ppid,
                ..Identity::default()
            };
        }
        let args = arguments(&fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default());
        // The link is only readable for our own processes; a full path in
        // argv[0] is the next best thing.
        let exe = fs::read_link(format!("/proc/{pid}/exe")).ok();
        let (path, place) = whereabouts(exe, &args);
        // One binary that is many programs says nothing about which one it is.
        let program = Some(basename(&path))
            .filter(|p| !p.is_empty() && !["busybox", "toybox", "coreutils"].contains(p));
        let (group, name, detail) = describe(&Raw {
            comm: &stat.comm,
            path: &path,
            args: &args,
            responsible: None,
            program,
            home: &self.home,
        });
        Identity {
            group: group.into(),
            name: name.into(),
            detail: detail.into(),
            path: clean(&path),
            place,
            user,
            ppid: stat.ppid,
        }
    }

    fn disk(&mut self, text: &str) -> Option<Flow> {
        diskstats(text, |name| {
            // Loop, device-mapper, RAID and zram devices sit on top of real
            // ones, so counting them would count the same bytes twice.
            *self
                .drives
                .entry(name.to_string())
                .or_insert_with(|| Path::new("/sys/block").join(name).join("device").exists())
        })
    }

    fn net(&mut self, text: &str) -> Option<Flow> {
        let flow = netdev(text, |name| {
            *self.links.entry(name.to_string()).or_insert_with(|| {
                Path::new("/sys/class/net")
                    .join(name)
                    .join("device")
                    .exists()
            })
        });
        flow.real.or_else(|| {
            // One that was unplugged is no reason to count something else, whose
            // whole past would then seem to have happened just now.
            let had_real = self.links.values().any(|real| *real);
            flow.any.filter(|_| !had_real)
        })
    }
}

/// Reads small files of /proc over and over, into the same memory. It leaves out
/// what `fs::read_to_string` does to find out how much there is to read: /proc
/// does not say, and the questions cost as much as the answer.
#[derive(Default)]
pub(super) struct Files {
    path: String,
    buf: Vec<u8>,
    stat: Vec<u8>,
    other: Vec<u8>,
}

impl Files {
    fn read(&mut self, path: &CStr) -> Option<&str> {
        std::str::from_utf8(slurp(path, &mut self.buf)?).ok()
    }

    pub(super) fn read_of<'a>(
        &mut self,
        pid: i32,
        name: &str,
        buf: &'a mut Vec<u8>,
    ) -> Option<&'a str> {
        std::str::from_utf8(self.bytes_of(pid, name, buf)?).ok()
    }

    fn bytes_of<'a>(&mut self, pid: i32, name: &str, buf: &'a mut Vec<u8>) -> Option<&'a [u8]> {
        self.path.clear();
        write!(self.path, "/proc/{pid}/{name}\0").ok()?;
        slurp(CStr::from_bytes_with_nul(self.path.as_bytes()).ok()?, buf)
    }
}

/// The whole file, in `buf`.
fn slurp<'a>(path: &CStr, buf: &'a mut Vec<u8>) -> Option<&'a [u8]> {
    if buf.is_empty() {
        buf.resize(4096, 0);
    }
    // SAFETY: the path is NUL-terminated.
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let mut len = 0;
    let whole = loop {
        let room = &mut buf[len..];
        // SAFETY: the pointer and length are those of `room`.
        match unsafe { libc::read(fd, room.as_mut_ptr().cast(), room.len()) } {
            0 => break true,
            n if n > 0 => len += n as usize,
            _ if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted => {}
            _ => break false, // the process has exited
        }
        if len == buf.len() {
            buf.resize(len * 2, 0);
        }
    };
    // SAFETY: opened above and not used afterwards.
    unsafe { libc::close(fd) };
    whole.then_some(&buf[..len])
}

/// The path of a program, and its place if that is certain: a program can call itself
/// anything in its arguments. That will do for a name, but says nothing about where it is.
/// A folder named `x.app` counts as an app here too, so all that is in it is in one place.
fn whereabouts(exe: Option<PathBuf>, args: &[String]) -> (String, Vec<u8>) {
    use std::os::unix::ffi::OsStrExt;
    let Some(exe) = exe else {
        let says = args
            .first()
            .filter(|a| a.starts_with('/') && !a.starts_with("/proc/"));
        return (says.cloned().unwrap_or_default(), Vec::new());
    };
    let file = exe.as_os_str().as_bytes();
    // A file can really be named so, and then counts as the one without.
    let file = file.strip_suffix(b" (deleted)").unwrap_or(file);
    (
        String::from_utf8_lossy(file).into_owned(),
        place(file, None),
    )
}

/// Every argument ends in a NUL, except in a program that wrote its own title there.
fn arguments(cmdline: &[u8]) -> Vec<String> {
    if cmdline.is_empty() {
        return Vec::new();
    }
    let all = cmdline.strip_suffix(b"\0").unwrap_or(cmdline);
    all.split(|&b| b == 0)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// The fields of /proc/<pid>/stat we use.
struct Stat<'a> {
    comm: Cow<'a, str>,
    ppid: i32,
    flags: u64,
    /// Page faults that needed no disk: its own, and those of children it has collected.
    faults: u64,
    collected_faults: u64,
    /// User plus system time, in clock ticks.
    cpu: u64,
    threads: u64,
    /// Clock ticks after boot.
    start: u64,
    /// Where its stack begins, which is somewhere else after every `exec`. 0 if that is
    /// not for us to know.
    stack: u64,
}

impl<'a> Stat<'a> {
    /// Bytes and not text: a name can be anything, and the kernel cuts long ones
    /// after 15 bytes, also in the middle of a character.
    fn parse(line: &'a [u8]) -> Option<Self> {
        // The name can contain spaces and parentheses, so find its end from the right.
        let open = line.iter().position(|&b| b == b'(')?;
        let close = line.iter().rposition(|&b| b == b')')?;
        let numbers = std::str::from_utf8(line.get(close + 2..)?).ok()?;
        let f: Vec<&str> = numbers.split_ascii_whitespace().collect();
        // f[0] is field 3 of proc(5).
        let n = |field: usize| f.get(field - 3)?.parse::<u64>().ok();
        Some(Stat {
            comm: String::from_utf8_lossy(line.get(open + 1..close)?),
            ppid: f.get(1)?.parse().ok()?,
            flags: n(9)?,
            faults: n(10)?,
            collected_faults: n(11)?,
            cpu: n(14)? + n(15)?,
            threads: n(20)?,
            start: n(22)?,
            stack: n(28).unwrap_or(0),
        })
    }
    /// A zombie, or about to be one. A program can go on without its main thread, and
    /// is listed as a zombie then too, but still counts its other threads.
    fn ended(&self) -> bool {
        self.flags & PF_EXITING != 0 && self.threads <= 1
    }
    fn cpu_ns(&self) -> u64 {
        self.cpu * tick_ns()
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

fn tick_ns() -> Nanos {
    SEC / ticks_per_second()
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
    let line = fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(Stat::parse(&line)?.start_us())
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

/// What went through the network.
#[derive(Default)]
struct Traffic {
    /// Through physical interfaces.
    real: Option<Flow>,
    /// Through all but loopback, which is what counts in a container.
    any: Option<Flow>,
}

fn netdev(text: &str, mut is_real: impl FnMut(&str) -> bool) -> Traffic {
    let mut sum = Traffic::default();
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
        add(&mut sum.any);
        if is_real(name) {
            add(&mut sum.real);
        }
    }
    sum
}

/// AMD publishes its load in sysfs. For NVIDIA see `nvml`; Intel needs root, so
/// there the line is left out.
fn gpu(device: &Path) -> Option<Gpu> {
    let number = |name: &str| -> Option<u64> {
        let text = fs::read_to_string(device.join(name)).ok()?;
        text.trim().parse().ok()
    };
    Some(Gpu {
        busy: (number("gpu_busy_percent")? as f64 / 100.0).min(1.0),
        memory: number("mem_info_vram_used").unwrap_or(0),
        memory_total: number("mem_info_vram_total"),
    })
}

/// Bytes (free, total), asked for on a thread of its own: a home on the network can
/// answer late or never, which a sample of everything else must not wait for.
struct Space {
    answers: Receiver<(Instant, Option<(u64, u64)>)>,
    last: Option<(Instant, Option<(u64, u64)>)>,
}

impl Space {
    fn watch(home: String) -> Self {
        let (tx, answers) = mpsc::channel();
        std::thread::spawn(move || loop {
            let answer = space(&home);
            if tx.send((Instant::now(), answer)).is_err() {
                return;
            }
            std::thread::sleep(SPACE_EVERY);
        });
        Space {
            answers,
            last: None,
        }
    }

    /// `None` as long as there is no answer, and again when they stop coming.
    fn at(&mut self, now: Instant) -> Option<(u64, u64)> {
        self.last = self.answers.try_iter().last().or(self.last);
        let (then, space) = self.last?;
        space.filter(|_| now.saturating_duration_since(then) < SPACE_HOLDS)
    }
}

/// Of the volume that holds `home`, or of `/` if there is no such directory or its
/// volume has no size, like some that programs provide. One that is there but fails
/// to answer is unknown: the figures of `/` would pass for its own.
fn space(home: &str) -> Option<(u64, u64)> {
    let ask = |path: &str| -> std::io::Result<Option<(u64, u64)>> {
        let path = CString::new(path)?;
        // SAFETY: zeroed is valid for statvfs, the path is NUL-terminated.
        let s = unsafe {
            let mut s: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(path.as_ptr(), &mut s) != 0 {
                return Err(Error::last_os_error());
            }
            s
        };
        // These fields are narrower on some architectures.
        #[allow(clippy::unnecessary_cast)]
        let unit = s.f_frsize as u64;
        Ok((s.f_blocks > 0).then_some((s.f_bavail * unit, s.f_blocks * unit)))
    };
    match ask(home) {
        Ok(Some(space)) => Some(space),
        Err(e) if e.kind() != ErrorKind::NotFound => None,
        _ => ask("/").ok()?,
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
        let line = b"42 (a) b (c) S 7 42 42 0 -1 2097152 1 2 3 4 150 50 9 9 20 0 1 0 12345 1 1";
        let s = Stat::parse(line).unwrap();
        assert_eq!(
            (&*s.comm, s.ppid, s.cpu, s.start),
            ("a) b (c", 7, 200, 12345)
        );
        assert_eq!((s.faults, s.collected_faults), (1, 2));
        assert!(s.flags & PF_KTHREAD != 0);
        assert!(Stat::parse(b"").is_none() && Stat::parse(b"42 (sh)").is_none());
    }

    /// Both lines as the kernel wrote them.
    #[test]
    fn a_program_that_goes_on_without_its_main_thread_has_not_ended() {
        let zombie = b"22 (par) Z 19 1 1 0 -1 4227148 29 0 0 0 0 0 0 0 20 0 1 0 19036729 0 0";
        assert!(Stat::parse(zombie).unwrap().ended());
        let writing = b"16 (svc) Z 1 1 1 0 -1 4227084 390 0 0 0 0 38 0 0 20 0 2 0 19036729 0 0";
        assert!(!Stat::parse(writing).unwrap().ended());
        let running = b"1 (sh) S 0 1 1 0 -1 4194560 390 0 0 0 0 38 0 0 20 0 1 0 19036729 0 0";
        assert!(!Stat::parse(running).unwrap().ended());
    }

    /// The kernel cuts names after 15 bytes. Whoever has one that is not text any
    /// more must not be missing from the list, or could hide on purpose.
    #[test]
    fn a_name_cut_in_the_middle_of_a_character_hides_nobody() {
        use std::os::unix::process::CommandExt;
        let file = std::env::temp_dir().join(format!("a日本語日本語{}", std::process::id()));
        std::os::unix::fs::symlink("/bin/sleep", &file).unwrap();
        let mut child = std::process::Command::new(&file)
            .arg0("sleep")
            .arg("60")
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        std::thread::sleep(Duration::from_millis(100));
        let comm = fs::read(format!("/proc/{pid}/comm")).unwrap();
        let s = Collector::new().unwrap().sample().unwrap();
        let found = s.procs.iter().find(|p| p.key.pid == pid);
        let found = found.map(|p| (p.identity.name.to_string(), started(pid)));
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_file(&file).unwrap();
        assert!(std::str::from_utf8(&comm).is_err(), "nothing was cut");
        let (name, start) = found.expect("it is listed");
        assert!(name.starts_with("a日本語日") && start.is_some(), "{name}");
    }

    /// Nobody but its owner and root may read what a zombie did with the disk, but that
    /// is over, so there is nothing kept from us.
    #[test]
    fn a_zombie_has_ended_and_whoever_runs_has_not() {
        let mut c = Collector::new().unwrap();
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let s = c.sample().unwrap();
            let ended = |pid| s.procs.iter().find(|p| p.key.pid == pid).unwrap().ended;
            assert!(!ended(std::process::id() as i32));
            if ended(pid) {
                break;
            }
            assert!(Instant::now() < end, "it never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait().unwrap();
    }

    /// The kernel adds what a child did to its parent once that collects it.
    #[test]
    fn what_a_child_has_written_is_not_its_parents_doing() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Child, Command, Stdio};
        const SIZE: u64 = 32 << 20;
        /// Leaves nothing behind, however the test ends.
        struct Shell(Child, PathBuf);
        impl Drop for Shell {
            fn drop(&mut self) {
                // The other shell ends by itself when there is nothing left to read.
                let _ = (self.0.kill(), self.0.wait());
                let _ = fs::remove_file(&self.1);
            }
        }
        let written = |io: &str| Some(process_io(&fs::read_to_string(io).ok()?)?.written);
        // Not in /tmp, which is often in memory. What is written there does not count.
        let file = PathBuf::from(format!("/var/tmp/wut-child-{}", std::process::id()));
        let mine = || written("/proc/thread-self/io");
        let before = mine();
        let tried = fs::write(&file, [1; 1 << 16]);
        let counts = mine() > before;
        let _ = fs::remove_file(&file);
        if let Err(e) = tried {
            eprintln!("not tested: cannot write to /var/tmp: {e}");
            return;
        }
        if !counts {
            eprintln!("not tested: the kernel does not count what is written to /var/tmp");
            return;
        }
        // Each shell says so when the one it has waited for is gone.
        let script = format!(
            "(head -c {SIZE} /dev/zero > {}; echo; read x); echo; read x; exit",
            file.display()
        );
        let shell = Command::new("/bin/sh")
            .args(["-c", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut shell = Shell(shell, file);
        let pid = shell.0.id() as i32;
        let mut says = BufReader::new(shell.0.stdout.take().unwrap()).lines();
        let mut c = Collector::new().unwrap();
        let mut shows = |pid| {
            let s = c.sample().unwrap();
            let p = s.procs.into_iter().find(|p| p.key.pid == pid).unwrap();
            p.usage.unwrap().disk.unwrap().written
        };
        says.next().unwrap().unwrap();
        let before = shows(pid);
        shell.0.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        says.next().unwrap().unwrap();
        let mut after = vec![shows(pid)];
        // By then every process is read again, idle or not.
        std::thread::sleep(Duration::from_millis(600));
        after.push(shows(pid));
        let raw = written(&format!("/proc/{pid}/io")).unwrap();
        assert!(raw >= SIZE, "the kernel has added only {raw} bytes");
        let most = after.into_iter().max().unwrap() - before;
        assert!(most < SIZE / 8, "{most} bytes on the parent");
    }

    #[test]
    fn arguments_with_and_without_a_last_nul() {
        assert_eq!(arguments(b"sh\0-c\0\0"), ["sh", "-c", ""]);
        assert_eq!(arguments(b"nginx: worker"), ["nginx: worker"]);
        assert!(arguments(b"").is_empty());
    }

    #[test]
    fn what_a_program_calls_itself_is_not_where_it_is() {
        use std::os::unix::ffi::OsStrExt;
        let args = ["/opt/x/svc".to_string()];
        let exe = |p: &[u8]| Some(PathBuf::from(std::ffi::OsStr::from_bytes(p)));
        let at = |path: &str, place: &[u8]| (path.to_string(), place.to_vec());
        assert_eq!(whereabouts(None, &args), at("/opt/x/svc", b""));
        assert_eq!(whereabouts(None, &[]), at("", b""));
        let real = exe(b"/usr/bin/svc (deleted)");
        assert_eq!(
            whereabouts(real, &args),
            at("/usr/bin/svc", b"/usr/bin/svc")
        );
        // Two folders whose names are no text are still two.
        let real = exe(b"/n/\xff/svc");
        let (path, place) = whereabouts(real, &args);
        assert_eq!((&*path, &*place), ("/n/\u{fffd}/svc", &b"/n/\xff/svc"[..]));
    }

    /// Its name is the same after that, but it is another program.
    #[test]
    fn an_exec_of_another_program_of_the_same_name_is_noticed() {
        use std::os::unix::ffi::OsStrExt;
        let dirs = ["one", "two"].map(|d| {
            let dir = std::env::temp_dir().join(format!("wut-{}/{d}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            crate::sys::tests::copy_program(Path::new("/bin/sh"), &dir.join("zsh-like"));
            dir.join("zsh-like")
        });
        let script = format!("read x; exec {} -c 'read y; :'", dirs[1].display());
        let mut child = std::process::Command::new(&dirs[0])
            .args(["-c", &script])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut c = Collector::new().unwrap();
        let mut place = || {
            let s = c.sample().unwrap();
            let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
            p.identity.place.clone()
        };
        let bytes = |p: &PathBuf| p.as_os_str().as_bytes().to_vec();
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(place(), bytes(&dirs[0]));
        }
        std::io::Write::write_all(child.stdin.as_mut().unwrap(), b"\n").unwrap();
        let end = Instant::now() + Duration::from_secs(5);
        while place() != bytes(&dirs[1]) {
            assert!(Instant::now() < end, "it was not noticed");
            std::thread::sleep(Duration::from_millis(50));
        }
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(dirs[0].parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn an_unplugged_interface_is_not_replaced_by_virtual_ones() {
        let mut c = Collector::new().unwrap();
        let line = |name: &str, n: u32| format!("{name}: {n} 0 0 0 0 0 0 0 {n} 0\n");
        c.links = Map::from_iter([("eth0".to_string(), true), ("tun0".to_string(), false)]);
        let both = line("eth0", 5) + &line("tun0", 999);
        assert_eq!(c.net(&both).unwrap().read, 5);
        assert_eq!(c.net(&line("tun0", 999)), None);
        c.links.remove("eth0");
        assert_eq!(c.net(&line("tun0", 999)).unwrap().read, 999);
    }

    #[test]
    fn drives_are_summed_and_graphics_cards_read_from_their_files() {
        assert_eq!(process_io("read_bytes: 5\n"), None);
        let io = "rchar: 9\nread_bytes: 5\nwrite_bytes: 6\ncancelled_write_bytes: 0\n";
        assert_eq!(
            process_io(io),
            Some(Flow {
                read: 5,
                written: 6
            })
        );
        let dir = std::env::temp_dir().join(format!("wut-card-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let none = gpu(&dir).is_none();
        fs::write(dir.join("gpu_busy_percent"), "42\n").unwrap();
        fs::write(dir.join("mem_info_vram_total"), "1024\n").unwrap();
        let card = gpu(&dir);
        fs::remove_dir_all(&dir).unwrap();
        let card = card.unwrap();
        assert!(none, "a card that does not tell its load has no line");
        assert_eq!((card.busy, card.memory_total), (0.42, Some(1024)));
    }

    /// Homes often have a volume of their own, and `/` can be a small image that is
    /// full by design.
    #[test]
    fn free_space_is_that_of_the_volume_with_the_home_directory() {
        let space = |home: &str| space(home).unwrap();
        let df = |path: &str| {
            let out = std::process::Command::new("df")
                .args(["-Pk", path])
                .output();
            let out = String::from_utf8(out.unwrap().stdout).unwrap();
            let line: Vec<&str> = out.lines().nth(1).unwrap().split_whitespace().collect();
            let kib = |i: usize| line[i].parse::<u64>().unwrap();
            (kib(3), kib(1))
        };
        // Everywhere a volume of its own.
        let (_, dev) = space("/dev");
        assert_eq!(dev.div_ceil(1024), df("/dev").1);
        // One that is partly used, so that free and total cannot be mistaken.
        let (free, total) = space("/");
        let expected = df("/");
        assert_ne!(dev, total);
        assert_eq!(total.div_ceil(1024), expected.1);
        // Others write to it meanwhile.
        assert!((free / 1024).abs_diff(expected.0) < expected.1 / 50);
        // No home, one that is not there, and one whose volume has no size.
        for home in ["", "/no/such/home", "/proc"] {
            assert_eq!(space(home).1, total, "{home}");
        }
        // One that is not simply missing: `/` must not pass for it.
        assert_eq!(super::space(&"x".repeat(5000)), None);
    }

    #[test]
    fn free_space_is_unknown_until_a_volume_answers_and_when_it_stops() {
        let mut c = Collector::new().unwrap();
        let (tx, answers) = mpsc::channel();
        c.space = Space {
            answers,
            last: None,
        };
        assert_eq!(c.sample().unwrap().space, None);
        let t = Instant::now();
        let after = |s| t + Duration::from_secs(s);
        tx.send((t, Some((1, 9)))).unwrap();
        tx.send((after(2), Some((2, 9)))).unwrap();
        assert_eq!(c.space.at(after(2)), Some((2, 9)));
        assert_eq!(c.space.at(after(7)), Some((2, 9)), "one answer is late");
        assert_eq!(c.space.at(after(8)), None);
        tx.send((after(60), Some((3, 9)))).unwrap();
        assert_eq!(c.space.at(after(60)), Some((3, 9)), "it is back");
        tx.send((after(62), None)).unwrap();
        assert_eq!(c.space.at(after(62)), None, "it failed");

        // And the thread that asks, from its first answer on.
        c.space = Space::watch("/dev".into());
        let found = (0..100).find_map(|_| {
            std::thread::sleep(Duration::from_millis(10));
            c.sample().unwrap().space
        });
        assert_eq!(found.unwrap().1, space("/dev").unwrap().1);
    }

    #[test]
    fn cores_of_several_kinds_are_grouped_fastest_first() {
        let root = std::env::temp_dir().join(format!("wut-cpus-{}", std::process::id()));
        let write = |path: &str, text: &str| {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let read = || -> Vec<(String, Vec<usize>)> {
            let all = clusters(&root).into_iter();
            all.map(|c| (c.name, c.cores)).collect()
        };
        write("system/cpu/online", "0-3\n");
        let same = read();
        for (id, capacity) in [(0, 400), (1, 400), (2, 1024), (3, 1024)] {
            let file = format!("system/cpu/cpu{id}/cpu_capacity");
            write(&file, &format!("{capacity}\n"));
        }
        let arm = read();
        write("cpu_core/cpus", "0-1\n");
        write("cpu_atom/cpus", "2-3\n");
        let intel = read();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(same, [("".into(), vec![0, 1, 2, 3])]);
        let named = |fast, slow| [("Performance".into(), fast), ("Efficiency".into(), slow)];
        assert_eq!(arm, named(vec![2, 3], vec![0, 1]));
        assert_eq!(intel, named(vec![0, 1], vec![2, 3]));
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
            netdev(net, |n| n == "eth0").real,
            Some(Flow {
                read: 5,
                written: 6
            })
        );
        assert_eq!(
            netdev(net, |_| false).any,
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
