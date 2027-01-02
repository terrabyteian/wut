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
use super::mounts::Mounts;
use super::nvml::Nvml;
use super::quiet::{Quiet, Reading};
use super::sharing::{self, Held, Holder, Sharing};
use super::unix::{interfaces, load, user_name, Interface};
use super::*;
use crate::fast::{Clock, Map, Nanos, MS, SEC};
use crate::identity::{basename, clean, command, describe, place, Raw};

/// A process keeps its pid and start time across `exec`, so an identity cached
/// forever can go stale.
const REIDENTIFY: Nanos = 60 * SEC;
/// Inode of the machine's own pid namespace (PROC_PID_INIT_INO).
const INITIAL_PID_NAMESPACE: &str = "pid:[4026531836]";
/// How often the volume with the home directory is asked for its free space.
const SPACE_EVERY: Duration = Duration::from_secs(2);
/// How long the list of processes is good for while none starts or ends.
const ROLL_CALL_EVERY: Nanos = 10 * SEC;
/// An answer older than this no longer counts: the volume has stopped answering.
const SPACE_HOLDS: Duration = Duration::from_secs(6);
/// An interface can get another address at any time, but hardly ever does.
const RELIST_INTERFACES: Duration = Duration::from_secs(10);
const PF_KTHREAD: u64 = 0x0020_0000;
/// Was forked, and has not started a program of its own.
const PF_FORKNOEXEC: u64 = 0x40;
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
    /// `usage` has the CPU time only, as nobody asked for the rest.
    partial: bool,
    facts: Facts,
    /// As of when `usage` was read. `None` if it has memory and we cannot see how much.
    held: Option<Held>,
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

impl Holder for Known {
    fn key(&self) -> ProcKey {
        self.key
    }
    fn held(&self) -> Held {
        self.held.unwrap_or_default()
    }
}

pub struct Collector {
    page: u64,
    home: String,
    space: Space,
    present: Present,
    known: Map<i32, Known>,
    /// Who was there in the last sample and is not in this one.
    gone: Map<i32, Account>,
    sharing: Sharing,
    rollups: Rollups,
    users: Map<u32, Arc<str>>,
    /// Block device or interface name → whether it is real hardware.
    drives: Map<String, bool>,
    links: Map<String, bool>,
    interfaces: Interfaces,
    mounts: Mounts,
    nvidia: Option<Nvml>,
    /// Whether that one says whom it works for.
    nvidia_tells: bool,
    drm: Drm,
    /// The graphics card that publishes its load, if any.
    gpu: Option<PathBuf>,
    wants: Wants,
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
            present: Present::default(),
            known: Map::default(),
            gone: Map::default(),
            sharing: Sharing::default(),
            rollups: Rollups::start()?,
            users: Map::default(),
            drives: Map::default(),
            links: Map::default(),
            interfaces: Interfaces::default(),
            mounts: Mounts::default(),
            gpu: (0..4)
                .map(|i| PathBuf::from(format!("/sys/class/drm/card{i}/device")))
                .filter_map(|device| Some((gpu(&device)?.memory_total, device)))
                // Not the one inside the processor, if there is another.
                .min_by_key(|(memory, _)| std::cmp::Reverse(*memory))
                .map(|(_, device)| device),
            nvidia_tells: nvidia.as_mut().is_some_and(|n| n.work(|_, _| {})),
            nvidia,
            drm: Drm::open(Path::new("/sys")),
            wants: Wants::default(),
            generation: 0,
            clock: Clock::start(),
            quiet: Quiet::default(),
            files: Files::default(),
        })
    }

    /// From the next sample on.
    pub fn want(&mut self, wants: Wants) {
        if !wants.machine {
            self.mounts = Mounts::default(); // it has threads
        }
        self.wants = wants;
    }

    pub fn host(&self) -> Host {
        let namespace = fs::read_link("/proc/self/ns/pid").unwrap_or_default();
        Host {
            chip: chip(),
            clusters: clusters(Path::new("/sys/devices")),
            core_ids: core_ids(Path::new("/sys/devices")),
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
        let stat = files.read(c"/proc/stat").context("reading /proc/stat")?;
        let (cores, born) = (cores(stat), born(stat));
        let tasks = files.read(c"/proc/loadavg").and_then(tasks);
        let procs = self.procs(&cores, born.zip(tasks), &mut files)?;
        let psi = files.read(c"/proc/pressure/memory").map(str::to_string);
        let meminfo = files.read(c"/proc/meminfo");
        let memory = memory(meminfo.context("reading /proc/meminfo")?, psi.as_deref());
        let mut machine = self.wants.machine.then(Machine::default);
        let mut disk = None;
        if let Some(text) = files.read(c"/proc/diskstats") {
            disk = self.disk(text);
            if let Some(m) = &mut machine {
                m.mounts = self.mounts.read(at, text);
            }
        }
        let mut net = None;
        if let Some(text) = files.read(c"/proc/net/dev") {
            net = self.net(text);
            if let Some(m) = &mut machine {
                m.links = self.interfaces.read(at, text);
            }
        }
        let gpu = match &self.nvidia {
            Some(card) => card.gpu(0),
            None => self.gpu.as_deref().and_then(gpu),
        };
        if let Some(m) = &mut machine {
            m.clock = clock(&mut files);
            m.cards = match &self.nvidia {
                Some(nvidia) => nvidia.cards(gpu, self.wants.cards),
                None => gpu
                    .map(|gpu| Card {
                        name: "AMD GPU".into(),
                        gpu: Some(gpu),
                        ..Card::default()
                    })
                    .into_iter()
                    .collect(),
            };
        }
        let sample = Sample {
            at,
            cores,
            procs,
            memory,
            load: load(),
            disk,
            net,
            gpu,
            machine,
            apps: self.wants.apps,
            // Only root would see all of it, and the drivers' figures are good.
            gpu_ns: None,
            space: self.space.at(at),
        };
        self.files = files;
        Ok(sample)
    }

    fn procs(
        &mut self,
        cores: &[Ticks],
        count: Option<(u64, u64)>,
        files: &mut Files,
    ) -> Result<Vec<RawProc>> {
        let now = self.clock.now();
        let apps = self.wants.apps;
        let mut quiet = self.quiet;
        let worked: u64 = cores.iter().map(|c| c.busy - c.interrupts).sum();
        quiet.begin(now, worked * tick_ns(), !apps);
        let mut present = std::mem::take(&mut self.present);
        present.update(now, count)?;
        self.generation += 1;
        let mut all = std::mem::take(&mut self.known);
        let mut out = Vec::with_capacity(all.len() + 16);
        let mut forked = Vec::new();
        let mut waiting = Vec::new();
        let mut drm = std::mem::take(&mut self.drm);
        drm.begin();
        let mut nvidia: Map<i32, u64> = Map::default();
        if let Some(cards) = self.nvidia.as_mut().filter(|_| self.nvidia_tells && apps) {
            cards.work(|pid, ns| *nvidia.entry(pid).or_default() += ns);
        }
        for &pid in &present.pids {
            // A process can exit at any point in here; then it is simply gone.
            // A pid cannot come round to another process between two sweeps.
            let complete = |k: &&Known| k.confirmed && !(apps && k.partial);
            let usage = match all.get(&pid).filter(complete) {
                Some(k) => quiet.wait(&k.usage),
                None => None,
            };
            if usage.is_some() {
                waiting.push((pid, out.len()));
            }
            let usage = usage.or_else(|| self.look(pid, &mut all, &mut quiet, files, now));
            let (Some(usage), Some(known)) = (usage, all.get_mut(&pid)) else {
                continue;
            };
            known.seen = self.generation;
            known.row = out.len();
            let fresh = known.usage.as_ref().is_some_and(|r| quiet.is_fresh(r));
            if drm.tells && apps {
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
            if known.held.is_some_and(|h| h.forked) {
                forked.push(pid);
            }
            out.push(RawProc {
                key: known.key,
                identity: known.identity.clone(),
                usage: Some(usage),
                fresh,
                ended: known.ended,
                service_disk: None,
                gpu_ns: (told && apps).then_some(known.gpu_ns),
                footing: match known.held {
                    _ if !apps => Footing::NotYet,
                    Some(_) => Footing::Sure,
                    None => Footing::Refused,
                },
                facts: known.facts,
            });
        }
        if !apps && quiet.catch_up() {
            for (pid, row) in waiting {
                let row: &mut RawProc = &mut out[row];
                let usage = self.look(pid, &mut all, &mut quiet, files, now);
                // One that has just ended stays as it was for this once.
                if let Some(known) = all.get(&pid).filter(|k| k.key == row.key) {
                    row.usage = usage.or(row.usage);
                    row.fresh = usage.is_some();
                    row.identity = known.identity.clone();
                    (row.ended, row.facts) = (known.ended, known.facts);
                }
            }
        }
        self.present = present;
        all.retain(|pid, k| {
            let here = k.seen == self.generation;
            if !here {
                self.gone.insert(*pid, std::mem::take(&mut k.io));
            }
            here
        });
        if !apps {
            self.gone.clear();
            self.known = all;
            self.drm = drm;
            self.quiet = quiet;
            return Ok(out);
        }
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
        for (id, took, told) in self.rollups.told.try_iter() {
            self.sharing.take(now, id, took, told);
        }
        let asks = self
            .sharing
            .settle(now, &all, &forked, |k, bytes, footing| {
                let row = &mut out[k.row];
                row.footing = footing;
                if let Some(usage) = &mut row.usage {
                    usage.footprint = bytes;
                }
            });
        for ask in asks {
            let _ = self.rollups.ask.send(ask);
        }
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
                        partial: false,
                        facts: Facts::default(),
                        held: None,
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
            known.facts = stat.facts(self.page);
            (known.io.parent, known.io.faults) = (stat.ppid, stat.faults);
            let cpu_ns = stat.cpu_ns();
            // Memory and disk hardly change without any CPU use.
            let last = known.usage.as_ref().filter(|_| !known.partial);
            let last = last.map(|r| r.value);
            let apps = self.wants.apps;
            known.partial = !apps;
            let usage = match last {
                _ if !apps => Usage {
                    cpu_ns,
                    footprint: 0,
                    disk: None,
                },
                Some(last) if same && last.cpu_ns == cpu_ns && !quiet.sweeping() => last,
                _ => {
                    let (mut usage, held) = self.usage(pid, &stat, files);
                    known.held = held;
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

    fn usage(&self, pid: i32, stat: &Stat, files: &mut Files) -> (Usage, Option<Held>) {
        let mut text = std::mem::take(&mut files.other);
        let statm = files.read_of(pid, "statm", &mut text).and_then(statm);
        let held = match statm {
            Some((private, code)) => Some(Held {
                private: private * self.page,
                code,
                forked: stat.flags & PF_FORKNOEXEC != 0,
                parent: stat.ppid,
                session: stat.session,
                faults: stat.faults,
            }),
            // It works in the memory of the kernel and has none of its own.
            None if stat.flags & PF_KTHREAD != 0 => Some(Held::default()),
            None => None,
        };
        let usage = Usage {
            cpu_ns: stat.cpu_ns(),
            // Without what others can have too; `sharing` does the rest.
            footprint: held.map_or(0, |h| h.private),
            // Only the owner and root may read this one.
            disk: files.read_of(pid, "io", &mut text).and_then(process_io),
        };
        files.other = text;
        (usage, held)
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
                comm: clean(&stat.comm).into(),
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
            comm: clean(&stat.comm).into(),
            command: command(&args).into(),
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

/// Reads what processes share, on a thread of its own: with a large process that takes
/// too long for a sample to wait for.
struct Rollups {
    ask: std::sync::mpsc::Sender<sharing::Ask>,
    /// The number of who was asked about, and how long that took.
    told: std::sync::mpsc::Receiver<(i32, Nanos, Vec<Told>)>,
}

type Told = (ProcKey, Option<sharing::Reading>);

impl Rollups {
    fn start() -> Result<Self> {
        let (ask, asked) = std::sync::mpsc::channel::<sharing::Ask>();
        let (tell, told) = std::sync::mpsc::channel();
        let read = move || {
            let (mut files, mut buf) = (Files::default(), Vec::new());
            for (id, whom) in asked {
                let start = Instant::now();
                let mut one = |key: ProcKey| {
                    let text = files.read_of(key.pid, "smaps_rollup", &mut buf);
                    (key, text.and_then(sharing::Reading::parse))
                };
                let all = whom.into_iter().map(&mut one).collect();
                let took = start.elapsed().as_nanos() as Nanos;
                if tell.send((id, took, all)).is_err() {
                    return;
                }
            }
        };
        std::thread::Builder::new().spawn(read)?;
        Ok(Rollups { ask, told })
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
    state: u8,
    ppid: i32,
    session: i32,
    flags: u64,
    /// Page faults that needed no disk: its own, and those of children it has collected.
    faults: u64,
    collected_faults: u64,
    /// User plus system time, in clock ticks.
    cpu: u64,
    nice: i32,
    threads: u64,
    /// Clock ticks after boot.
    start: u64,
    /// Pages in memory.
    resident: u64,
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
        // f[0] is field 3 of proc(5). There are more than we use.
        let mut f = [""; 26];
        for (to, field) in f.iter_mut().zip(numbers.split_ascii_whitespace()) {
            *to = field;
        }
        let n = |field: usize| f.get(field - 3)?.parse::<u64>().ok();
        Some(Stat {
            comm: String::from_utf8_lossy(line.get(open + 1..close)?),
            state: *f.first()?.as_bytes().first()?,
            ppid: f.get(1)?.parse().ok()?,
            session: f.get(3)?.parse().ok()?,
            flags: n(9)?,
            faults: n(10)?,
            collected_faults: n(11)?,
            cpu: n(14)? + n(15)?,
            nice: f.get(16)?.parse().ok()?,
            threads: n(20)?,
            start: n(22)?,
            resident: n(24).unwrap_or(0),
            stack: n(28).unwrap_or(0),
        })
    }
    /// A zombie, or about to be one. A program can go on without its main thread, and
    /// is listed as a zombie then too, but still counts its other threads.
    fn ended(&self) -> bool {
        self.flags & PF_EXITING != 0 && self.threads <= 1
    }
    fn facts(&self, page: u64) -> Facts {
        Facts {
            state: Some(self.state.into()),
            threads: Some(self.threads as u32),
            nice: Some(self.nice),
            resident: Some(self.resident * page),
        }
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

/// What a process has read and written since it was started. Nothing if it is somebody
/// else's.
pub fn flow_of(key: ProcKey) -> Option<Flow> {
    let io = fs::read_to_string(format!("/proc/{}/io", key.pid)).ok()?;
    process_io(&io).filter(|_| started(key.pid) == Some(key.start_us))
}

/// When the process that has this pid now was started.
pub fn started(pid: i32) -> Option<u64> {
    let line = fs::read(format!("/proc/{pid}/stat")).ok()?;
    Some(Stat::parse(&line)?.start_us())
}

/// How many processes and threads have been started since boot.
fn born(stat: &str) -> Option<u64> {
    let line = stat.lines().find_map(|l| l.strip_prefix("processes "))?;
    line.trim().parse().ok()
}

/// How many processes and threads there are, as in "0.10 0.20 0.30 1/1234 5678".
fn tasks(loadavg: &str) -> Option<u64> {
    let (_, all) = loadavg.split_ascii_whitespace().nth(3)?.split_once('/')?;
    all.parse().ok()
}

/// Who is there. Asking the kernel for that means asking for every process, so it is only
/// done when one can have come or gone.
#[derive(Default)]
struct Present {
    pids: Vec<i32>,
    /// How many had ever been started, and how many there were.
    count: Option<(u64, u64)>,
    at: Nanos,
}

impl Present {
    fn update(&mut self, now: Nanos, count: Option<(u64, u64)>) -> Result<()> {
        // As many as before, and none of them new: they are the same ones. One that was
        // hidden from us can still turn up, when it goes on as another user.
        if count.is_some() && count == self.count && now - self.at < ROLL_CALL_EVERY {
            return Ok(());
        }
        (self.count, self.at) = (count, now);
        self.pids.clear();
        for entry in fs::read_dir("/proc").context("reading /proc")?.flatten() {
            let pid = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok());
            self.pids.extend(pid);
        }
        Ok(())
    }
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
        swap_total: get("SwapTotal"),
        free: get("MemFree"),
        cached: get("Cached"),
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

/// Pages that are not of files or meant to be shared, and pages of code. Pages of
/// libraries and shared buffers would count once per process, and an app's total would be
/// fiction. `None` if there is no memory to speak of: that is how it looks when a process
/// has ended, but also when only its main thread has.
fn statm(text: &str) -> Option<(u64, u64)> {
    let mut f = text.split_ascii_whitespace().map(|n| n.parse::<u64>().ok());
    let (size, resident, shared, code) = (f.next()??, f.next()??, f.next()??, f.next()??);
    (size > 0).then_some((resident.saturating_sub(shared), code))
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

/// One line of /proc/net/dev: the name of an interface, and what went through it.
fn interface(line: &str) -> Option<(&str, Flow)> {
    let (name, numbers) = line.split_once(':')?;
    let mut f = numbers.split_ascii_whitespace();
    let mut next = |skipped| f.nth(skipped).map(|n| n.parse().unwrap_or(0));
    let (read, written) = (next(0)?, next(7)?);
    Some((name.trim(), Flow { read, written }))
}

fn netdev(text: &str, mut is_real: impl FnMut(&str) -> bool) -> Traffic {
    let mut sum = Traffic::default();
    for (name, flow) in text.lines().filter_map(interface) {
        if name == "lo" {
            continue;
        }
        let add = |to: &mut Option<Flow>| {
            let s = to.get_or_insert_default();
            s.read += flow.read;
            s.written += flow.written;
        };
        add(&mut sum.any);
        if is_real(name) {
            add(&mut sum.real);
        }
    }
    sum
}

/// Network interfaces one by one, with the addresses they had a moment ago.
#[derive(Default)]
struct Interfaces {
    listed: Vec<(Interface, Link)>,
    at: Option<Instant>,
}

impl Interfaces {
    fn read(&mut self, now: Instant, netdev: &str) -> Vec<Link> {
        let rows = || netdev.lines().filter_map(interface);
        let known = |name: &str| self.listed.iter().any(|(i, _)| i.name == name);
        let fresh = self.at.is_some_and(|t| now - t < RELIST_INTERFACES);
        if !fresh || rows().count() != self.listed.len() || !rows().all(|(n, _)| known(n)) {
            self.at = Some(now);
            self.listed = interfaces().into_iter().map(link).collect();
        }
        let links = self.listed.iter().filter_map(|(i, link)| {
            let (_, flow) = rows().find(|(name, _)| *name == i.name)?;
            Some(Link {
                flow,
                ..link.clone()
            })
        });
        links.collect()
    }
}

fn link(i: Interface) -> (Interface, Link) {
    // The card's own address is better than none.
    let own = || {
        let file = Path::new("/sys/class/net").join(&i.name).join("address");
        fs::read_to_string(file).ok()
    };
    let address = i.address.clone().or_else(own);
    let address = address.map(|a| clean(a.trim())).filter(|a| !a.is_empty());
    let link = Link {
        name: clean(&i.name).into(),
        running: i.running,
        address: address.map(Into::into),
        flow: Flow::default(),
    };
    (i, link)
}

/// How fast the first core runs, in MHz.
fn clock(files: &mut Files) -> Option<f64> {
    let now = files.read(c"/sys/devices/system/cpu/cpufreq/policy0/scaling_cur_freq");
    if let Some(khz) = now.and_then(|t| t.trim().parse::<f64>().ok()) {
        return Some(khz / 1000.0);
    }
    // Where that is not for us to control, as in a virtual machine.
    let line = files.read(c"/proc/cpuinfo")?;
    let line = line.lines().find(|l| l.starts_with("cpu MHz"))?;
    line.split_once(':')?.1.trim().parse().ok()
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
    let ask = |path: &str| ask_for_space(&CString::new(path)?);
    match ask(home) {
        Ok(Some(space)) => Some(space),
        Err(e) if e.kind() != ErrorKind::NotFound => None,
        _ => ask("/").ok()?,
    }
}

/// Bytes (free, total) of the volume that this path is on, or nothing if it has no size.
pub(super) fn ask_for_space(path: &CStr) -> std::io::Result<Option<(u64, u64)>> {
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

/// The number of the core that each logical cpu is on. Two threads share one.
fn core_ids(devices: &Path) -> Vec<u32> {
    let id = |cpu: usize| -> Option<u32> {
        let path = devices.join(format!("system/cpu/cpu{cpu}/topology/core_id"));
        fs::read_to_string(path).ok()?.trim().parse().ok()
    };
    (0..).map_while(id).collect()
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
        let line = b"42 (a) b (c) S 7 42 41 0 -1 2097152 1 2 3 4 150 50 9 9 20 0 1 0 12345 1 1";
        let s = Stat::parse(line).unwrap();
        assert_eq!(
            (&*s.comm, s.ppid, s.session, s.cpu, s.start),
            ("a) b (c", 7, 41, 200, 12345)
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
            // Its memory goes a moment after it is said to end, and is unknown then, not 0.
            let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
            if ended(pid) && p.footing == Footing::Refused {
                break;
            }
            assert!(Instant::now() < end, "it never ended");
            std::thread::sleep(Duration::from_millis(20));
        }
        child.wait().unwrap();
    }

    #[test]
    fn whoever_comes_and_goes_is_noticed_in_the_next_sample() {
        let machine = Wants {
            apps: false,
            machine: true,
            cards: false,
        };
        for wants in [Wants::default(), machine] {
            let mut c = Collector::new().unwrap();
            c.want(wants);
            let mut there = |pid: i32| {
                let s = c.sample().unwrap();
                s.procs.iter().any(|p| p.key.pid == pid)
            };
            there(0);
            let mut child = std::process::Command::new("/bin/sleep")
                .arg("60")
                .spawn()
                .unwrap();
            let pid = child.id() as i32;
            let came = there(pid);
            child.kill().unwrap();
            child.wait().unwrap();
            assert!(came && !there(pid), "{wants:?}");
        }
    }

    #[test]
    fn the_list_of_processes_is_kept_while_nobody_comes_or_goes() {
        let mut present = Present::default();
        let mut asked = |secs: u64, count: Option<(u64, u64)>| {
            present.pids = vec![-1];
            present.update(SEC * 3600 + secs * SEC, count).unwrap();
            present.pids != [-1]
        };
        assert!(asked(0, Some((7, 3))));
        assert!(!asked(1, Some((7, 3))));
        assert!(asked(2, Some((8, 3))), "one ended and another started");
        assert!(asked(3, Some((8, 2))), "one ended");
        assert!(!asked(4, Some((8, 2))));
        assert!(asked(14, Some((8, 2))), "a hidden one could have turned up");
        assert!(
            asked(15, None) && asked(16, None),
            "there is no way to tell"
        );
        assert_eq!(
            born("cpu 1 2\nprocesses 1234\nprocs_running 1\n"),
            Some(1234)
        );
        assert_eq!(tasks("0.10 0.20 0.30 1/1234 5678\n"), Some(1234));
        assert_eq!((born("cpu 1 2\n"), tasks("0.10 0.20")), (None, None));
    }

    const SHARED: usize = 64 << 20;
    /// What a worker writes to of that, and as much again that it gets for itself.
    const PART: usize = 48 << 20;
    const FORKS: usize = 5;

    /// For the tests below to start: holds memory, shares it with the workers it forks, and
    /// says so. What happens then depends on `WUT_FORKS`:
    /// - `rewrite`: after a line of input a worker writes to much of what it shares.
    /// - `grow`: it also gets memory of its own, in large pages if there are any.
    /// - `replace`: workers end after a while, and others take their place.
    #[test]
    #[ignore = "only waits"]
    fn forks_and_waits() {
        let does = std::env::var("WUT_FORKS").unwrap_or_default();
        let (grows, replaces) = (does == "grow", does == "replace");
        end_with_parent();
        let mut held = vec![1_u8; SHARED];
        let mut pipe = [0; 2];
        // SAFETY: the workers only make system calls and write to memory that is theirs, so
        // it does not matter that the other threads of the tests are not there.
        let fork = |n: usize, held: &mut [u8], pipe: [i32; 2]| unsafe {
            if libc::fork() != 0 {
                return;
            }
            end_with_parent();
            if replaces {
                libc::usleep(500_000 + n as u32 % 4 * 200_000);
                libc::_exit(0);
            }
            if n == 0 && libc::read(pipe[0], [0_u8].as_mut_ptr().cast(), 1) == 1 {
                let fill = |at: *mut u8| (0..PART).step_by(4096).for_each(|i| at.add(i).write(2));
                if grows {
                    let (prot, flags) = (
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    );
                    let new = libc::mmap(std::ptr::null_mut(), PART, prot, flags, -1, 0);
                    if new == libc::MAP_FAILED {
                        libc::_exit(1);
                    }
                    libc::madvise(new, PART, libc::MADV_HUGEPAGE);
                    fill(new.cast());
                }
                fill(held.as_mut_ptr());
            }
            loop {
                libc::pause();
            }
        };
        // SAFETY: room for the two values it writes.
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        (0..FORKS).for_each(|n| fork(n, &mut held, pipe));
        println!("\nforked");
        if replaces {
            for n in 0..usize::MAX {
                // SAFETY: it may be told nothing about who has ended.
                unsafe { libc::wait(std::ptr::null_mut()) };
                fork(n, &mut held, pipe);
            }
        }
        let wait = || std::io::stdin().read_line(&mut String::new());
        let _ = wait();
        // SAFETY: one byte of a string.
        unsafe { libc::write(pipe[1], c"x".as_ptr().cast(), 1) };
        let _ = wait();
    }

    /// Ends the calling process with its parent, or at least some time later.
    fn end_with_parent() {
        // SAFETY: plain system calls.
        unsafe {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            libc::alarm(120);
        }
    }

    /// For the test below to start: its child goes on without a main thread.
    #[test]
    #[ignore = "only waits"]
    fn forks_one_without_its_main_thread() {
        extern "C" fn stay(_: *mut libc::c_void) -> *mut libc::c_void {
            end_with_parent();
            loop {
                // SAFETY: no preconditions.
                unsafe { libc::pause() };
            }
        }
        // SAFETY: the child has one thread, which is its main thread. It starts another,
        // which the C library allows after a fork, and leaves without cleaning up.
        unsafe {
            if libc::fork() == 0 {
                let mut thread = std::mem::zeroed();
                let null = std::ptr::null();
                let no = libc::pthread_create(&mut thread, null, stay, std::ptr::null_mut());
                if no != 0 {
                    libc::_exit(1);
                }
                libc::syscall(libc::SYS_exit, 0);
            }
        }
        println!("\nforked");
        let _ = std::io::stdin().read_line(&mut String::new());
    }

    /// Its memory is there, but the kernel shows zeros.
    #[test]
    fn memory_of_a_program_without_its_main_thread_is_unknown_and_not_zero() {
        let test = "sys::linux::tests::forks_one_without_its_main_thread";
        let helper = helper(test, "").expect("it starts");
        let pid = helper.0.id() as i32;
        let mut c = Collector::new().unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            let s = c.sample().unwrap();
            let p = s.procs.iter().find(|p| p.identity.ppid == pid);
            let p = p.expect("it runs on");
            assert!(!p.ended);
            if p.footing == Footing::Refused {
                break;
            }
            assert!(Instant::now() < end, "shown as {:?}", p.usage);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn private_memory_is_what_is_resident_and_not_shared() {
        assert_eq!(
            statm("105868 103823 657 1487 0 103210 0\n"),
            Some((103_166, 1487))
        );
        assert_eq!(statm("0 0 0 0 0 0 0\n"), None);
        assert_eq!(statm(""), None);
    }

    /// Kills it and waits for it, however the test ends.
    struct Helper(std::process::Child);
    impl Drop for Helper {
        fn drop(&mut self) {
            let _ = (self.0.kill(), self.0.wait());
        }
    }

    /// Runs one of the ignored tests here as a program of its own, until it has forked.
    fn helper(test: &str, does: &str) -> Option<Helper> {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        let child = Command::new(std::env::current_exe().unwrap())
            .args([test, "--exact", "--ignored", "--nocapture"])
            .env("RUST_TEST_THREADS", "1")
            .env("WUT_FORKS", does)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut helper = Helper(child);
        let says = BufReader::new(helper.0.stdout.take().unwrap()).lines();
        let told = says.map_while(Result::ok).any(|l| l == "forked");
        told.then_some(helper)
    }

    /// What is shown of one `forks_and_waits`.
    #[derive(Debug)]
    struct Shown {
        mb: u64,
        marked: bool,
        /// Of each process, if it is known.
        each: Vec<Option<u64>>,
    }

    impl Shown {
        fn is_near(&self, mb: usize) -> bool {
            let mb = mb as u64 >> 20;
            (mb * 9 / 10..mb * 5 / 4).contains(&self.mb)
        }
    }

    /// Some of those, and wut as far as it goes without a screen.
    struct Watch(Vec<Helper>, Collector, crate::model::Model);

    impl Watch {
        fn new(does: &[&str]) -> Option<Self> {
            let test = "sys::linux::tests::forks_and_waits";
            let helpers = does.iter().map(|does| helper(test, does)).collect();
            let Some(helpers): Option<Vec<Helper>> = helpers else {
                eprintln!("not tested: no room for {SHARED} bytes and {FORKS} processes");
                return None;
            };
            let rollup = format!("/proc/{}/smaps_rollup", helpers[0].0.id());
            if !fs::read_to_string(rollup).is_ok_and(|r| r.contains("Pss_Anon:")) {
                eprintln!("not tested: this kernel does not say what is shared");
                return None;
            }
            let model = crate::model::Model::new(true);
            Some(Watch(helpers, Collector::new().unwrap(), model))
        }

        fn sample(&mut self) -> Vec<Shown> {
            std::thread::sleep(Duration::from_millis(100));
            let v = self.2.sample(self.1.sample().unwrap(), 0);
            let one = |h: &Helper| {
                let pid = h.0.id() as i32;
                let ours = |p: &crate::model::Proc| p.key.pid == pid || p.identity.ppid == pid;
                // One that has ended loses its arguments before its parent collects it, and
                // is then in an app of its own.
                let all = crate::model::group(&v.procs, ours);
                let each = all.iter().flat_map(|g| &g.members);
                let each = each.map(|&i| v.procs[i as usize].memory);
                Shown {
                    mb: all.iter().filter_map(|g| g.memory).sum::<u64>() >> 20,
                    marked: all.iter().any(|g| g.memory_estimated),
                    each: each.map(|m| Some(m? >> 20)).collect(),
                }
            };
            self.0.iter().map(one).collect()
        }

        /// Whether the machine has left the memory alone, as it does if there is enough.
        fn had_room(&self) -> bool {
            let room = self.0.iter().all(|h| {
                let status = fs::read_to_string(format!("/proc/{}/status", h.0.id()));
                let status = status.unwrap_or_default();
                let swap = status.lines().find_map(|l| l.strip_prefix("VmSwap:"));
                swap.is_some_and(|s| s.trim() == "0 kB")
            });
            if !room {
                eprintln!("not tested: some of it is in swap, or has been killed");
            }
            room
        }
    }

    #[test]
    fn memory_that_forked_processes_share_is_counted_once() {
        let Some(mut w) = Watch::new(&["wait"]) else {
            return;
        };
        let right = |s: &Shown| {
            let one = |m: &Option<u64>| m.is_some_and(|m| m < SHARED as u64 >> 21);
            s.is_near(SHARED) && !s.marked && s.each.len() == FORKS + 1 && s.each.iter().all(one)
        };
        // Read on a thread of its own, which may have to wait for its turn.
        let end = Instant::now() + Duration::from_secs(10);
        let mut last = w.sample();
        while !right(&last[0]) && Instant::now() < end {
            last = w.sample();
        }
        last.extend((0..3).flat_map(|_| w.sample()));
        if w.had_room() {
            assert!(
                last.iter().all(right),
                "{SHARED} bytes are shown as {last:?}"
            );
        }
    }

    /// Between two readings all workers are replaced more than once.
    #[test]
    fn the_total_stays_what_it_is_while_workers_are_replaced() {
        let Some(mut w) = Watch::new(&["replace"]) else {
            return;
        };
        let end = Instant::now() + Duration::from_secs(5);
        let mut all = Vec::new();
        while Instant::now() < end {
            all.extend(w.sample());
        }
        if w.had_room() {
            let wrong: Vec<_> = all.iter().filter(|s| !s.is_near(SHARED)).collect();
            assert!(wrong.is_empty(), "{SHARED} bytes are shown as {wrong:?}");
        }
    }

    /// One that gets no larger, and one that gets much of it with few page faults.
    #[test]
    fn a_worker_that_changes_what_it_shares_is_right_after_the_next_reading() {
        use std::io::Write;
        let Some(mut w) = Watch::new(&["rewrite", "grow"]) else {
            return;
        };
        let wants = [SHARED + PART, SHARED + 2 * PART];
        let end = Instant::now() + Duration::from_secs(20);
        let steady = |s: &[Shown], wants: [usize; 2]| {
            let mut both = s.iter().zip(wants);
            both.all(|(s, want)| s.is_near(want) && !s.marked)
        };
        let mut last = w.sample();
        while !steady(&last, [SHARED; 2]) && Instant::now() < end {
            last = w.sample();
        }
        for h in &mut w.0 {
            h.0.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        }
        // A reading that is far from the one before comes with a mark.
        let mut marked = [false; 2];
        while !steady(&last, wants) && Instant::now() < end {
            last = w.sample();
            for i in 0..2 {
                marked[i] |= last[i].is_near(wants[i]) && last[i].marked;
            }
        }
        if w.had_room() {
            assert!(
                steady(&last, wants),
                "{wants:?} bytes are shown as {last:?}"
            );
            assert_eq!(marked, [true; 2]);
        }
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
        // The other tests go on working while a sample is taken, in this same process. So
        // this is what the system says before, what the sample says, and the system again.
        let cpu = |c: &mut Collector| {
            let from = unix::own_cpu_ns();
            let s = c.sample().unwrap();
            let p = s.procs.into_iter().find(|p| p.key.pid == me).unwrap();
            assert_eq!(p.key.start_us, started(me).unwrap());
            assert!(p.usage.unwrap().footprint > 0 && p.footing == Footing::Sure);
            [from, p.usage.unwrap().cpu_ns, unix::own_cpu_ns()].map(|ns| ns as f64)
        };
        let before = cpu(&mut c);
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(400) {
            std::hint::black_box(0);
        }
        let after = cpu(&mut c);
        let ours = after[1] - before[1];
        let (least, most) = (after[0] - before[2], after[2] - before[0]);
        // Clock ticks are 10 ms.
        assert!(
            (least - 5e7..most + 5e7).contains(&ours),
            "/proc says {ours} ns, getrusage says {least} to {most} ns"
        );
    }
}
