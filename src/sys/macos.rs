//! macOS collector: sysctl, Mach host statistics and libproc.

use std::ffi::{c_int, c_void, CStr, CString};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{ensure, Context, Result};

use super::coalition::Coalitions;
use super::iokit::{core_kinds, Registry};
use super::ledger::Ledgers;
use super::quiet::{Quiet, Reading};
use super::unix::{load, user_name};
use super::*;
use crate::fast::{Clock, Map, Nanos, MS, SEC};
use crate::identity::{clean, describe, Raw};

/// `sizeof(struct kinfo_proc)` and the offsets we read, checked against the
/// SDK headers with `offsetof`. libc does not define this struct for macOS.
mod kinfo {
    pub const SIZE: usize = 648;
    pub const START_SEC: usize = 0;
    pub const START_USEC: usize = 8;
    pub const PID: usize = 40;
    pub const COMM: usize = 243;
    pub const COMM_LEN: usize = 17;
    pub const UID: usize = 420;
    pub const PPID: usize = 560;
}

/// How often a process's command line is re-read. A process keeps its pid and
/// start time across `exec`, so an identity cached forever can go stale.
const REIDENTIFY: Nanos = 60 * SEC;
/// The whole process table is 650 bytes a process, and hardly any of it is ever
/// news. Which pids exist is read every time; the table only when many are new,
/// and this often to notice a process that became another program. For our own
/// processes that shows sooner, see `Known::image`.
const TABLE_EVERY: Nanos = 5 * SEC;
/// Reading one entry costs the kernel a walk through the table, so from here on
/// it is cheaper to have it whole.
const SINGLY: usize = 6;
/// The unit of `Ticks` here.
const TICK: Nanos = 10 * MS;
const RESCAN_DRIVES: Duration = Duration::from_secs(5);
const RELIST_INTERFACES: Duration = Duration::from_secs(5);

extern "C" {
    fn mach_timebase_info(info: *mut u32) -> c_int;
}

type ResponsibleFn = unsafe extern "C" fn(c_int) -> c_int;

/// What the process table says about one process.
#[derive(Clone, Copy, PartialEq)]
struct Entry {
    key: ProcKey,
    comm: [u8; kinfo::COMM_LEN],
    uid: u32,
    ppid: i32,
}

impl Entry {
    fn parse(k: &[u8; kinfo::SIZE]) -> Self {
        let mut comm = [0; kinfo::COMM_LEN];
        comm.copy_from_slice(&k[kinfo::COMM..kinfo::COMM + kinfo::COMM_LEN]);
        Entry {
            key: ProcKey {
                pid: i32_at(k, kinfo::PID),
                start_us: start_us(k),
            },
            comm,
            uid: i32_at(k, kinfo::UID) as u32,
            ppid: i32_at(k, kinfo::PPID),
        }
    }
}

struct Known {
    entry: Entry,
    /// It has another name than when it was identified.
    renamed: bool,
    identity: Arc<Identity>,
    read_at: Option<Nanos>,
    /// The first read can land between `fork` and `exec`, so it is repeated.
    confirmed: bool,
    /// libproc would not report its usage, so its ledger has to do. Asked again
    /// only when the identity is re-read, since a third of all processes always
    /// refuse.
    refused: bool,
    usage: Option<Reading<Usage>>,
    /// The UUID of its executable, which comes with its usage.
    image: Option<u128>,
    coalition: Option<u64>,
    /// What a GPU has done for it since we first saw it.
    gpu_ns: u64,
    seen: u64,
}

impl Known {
    fn new(entry: Entry, coalitions: &Coalitions) -> Self {
        Known {
            entry,
            renamed: false,
            identity: Arc::default(),
            read_at: None,
            confirmed: false,
            refused: false,
            usage: None,
            image: None,
            seen: 0,
            coalition: coalitions.of(entry.key.pid),
            gpu_ns: 0,
        }
    }
}

pub struct Collector {
    host_port: libc::mach_port_t,
    timebase: (u64, u64),
    page: u64,
    total_memory: u64,
    registry: Registry,
    tells_gpu_use: bool,
    /// What the GPU has done for everybody since we started.
    gpu_ns: u64,
    coalitions: Coalitions,
    ledgers: Option<Ledgers>,
    scanned_at: Instant,
    known: Map<i32, Known>,
    /// As in the last sample.
    pids: Vec<i32>,
    table_at: Option<Nanos>,
    generation: u64,
    /// Some process has to be looked at again.
    unsettled: bool,
    users: Map<u32, Arc<str>>,
    home: String,
    responsible: Option<ResponsibleFn>,
    clock: Clock,
    quiet: Quiet,
    buf: Vec<u8>,
    args_buf: Vec<u8>,
    net: NetCounters,
}

impl Collector {
    pub fn new() -> Result<Self> {
        let total_memory = sysctl_u64(c"hw.memsize").context("reading hw.memsize")?;
        let mut tb = [0u32; 2]; // struct mach_timebase_info { numer, denom }
                                // SAFETY: plain out-parameter; the symbol lookup has the documented
                                // signature `pid_t (pid_t)` and is optional.
        let (host_port, responsible) = unsafe {
            mach_timebase_info(tb.as_mut_ptr());
            let f = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"responsibility_get_pid_responsible_for_pid".as_ptr(),
            );
            #[allow(deprecated)] // libc suggests the mach2 crate; not worth a dependency
            let port = libc::mach_host_self();
            (
                port,
                (!f.is_null()).then(|| std::mem::transmute::<*mut c_void, ResponsibleFn>(f)),
            )
        };
        ensure!(tb[1] != 0, "the kernel reported no timebase");
        let mut registry = Registry::new();
        // What was done before now is nobody's news.
        let tells_gpu_use = registry.gpu_work(|_, _| {});
        Ok(Collector {
            host_port,
            timebase: (tb[0].into(), tb[1].into()),
            // SAFETY: sysconf has no preconditions.
            page: unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64,
            total_memory,
            registry,
            tells_gpu_use,
            gpu_ns: 0,
            coalitions: Coalitions::new(),
            ledgers: Ledgers::open(),
            scanned_at: Instant::now(),
            known: Map::default(),
            pids: Vec::new(),
            table_at: None,
            generation: 0,
            unsettled: false,
            users: Map::default(),
            home: std::env::var("HOME").unwrap_or_default(),
            responsible,
            clock: Clock::start(),
            quiet: Quiet::default(),
            buf: Vec::new(),
            args_buf: vec![0; sysctl_u64(c"kern.argmax").unwrap_or(1 << 20) as usize],
            net: NetCounters::default(),
        })
    }

    pub fn host(&self) -> Host {
        let boot: Option<libc::timeval> = sysctl(c"kern.boottime");
        let boot = boot.map_or(SystemTime::now(), |tv| {
            SystemTime::UNIX_EPOCH + Duration::from_secs(tv.tv_sec as u64)
        });
        Host {
            chip: sysctl_text(c"machdep.cpu.brand_string").unwrap_or_else(|| "Mac".into()),
            clusters: clusters(),
            boot,
            is_root: unix::is_root(),
            sees_everything: true,
            tells_gpu_use: self.tells_gpu_use,
        }
    }

    pub fn sample(&mut self) -> Result<Sample> {
        if self.scanned_at.elapsed() > RESCAN_DRIVES {
            self.registry.rescan();
            self.scanned_at = Instant::now();
        }
        let at = Instant::now();
        let cores = self.cores()?;
        let procs = self.procs(&cores)?;

        Ok(Sample {
            at,
            cores,
            procs,
            memory: self.memory()?,
            load: load(),
            disk: self.registry.disk(),
            net: self.net.read(),
            gpu: self.registry.gpu(),
            gpu_ns: self.tells_gpu_use.then_some(self.gpu_ns),
            space: space(),
        })
    }

    fn cores(&self) -> Result<Vec<Ticks>> {
        let (mut count, mut info, mut len) = (0u32, std::ptr::null_mut::<i32>(), 0u32);
        // SAFETY: on success `info` points at `count` load records that we
        // copy out before giving the pages back.
        unsafe {
            let rc = libc::host_processor_info(
                self.host_port,
                libc::PROCESSOR_CPU_LOAD_INFO,
                &mut count,
                &mut info,
                &mut len,
            );
            ensure!(
                rc == 0 && !info.is_null(),
                "host_processor_info failed ({rc})"
            );
            let states = libc::CPU_STATE_MAX as usize;
            let raw = std::slice::from_raw_parts(info.cast::<u32>(), count as usize * states);
            let ticks = raw
                .chunks_exact(states)
                .map(|c| {
                    let total: u64 = c.iter().map(|&t| u64::from(t)).sum();
                    let idle = u64::from(c[libc::CPU_STATE_IDLE as usize]);
                    Ticks {
                        busy: total - idle,
                        total,
                        interrupts: 0, // part of kernel_task
                    }
                })
                .collect();
            #[allow(deprecated)] // as above
            let task = libc::mach_task_self();
            libc::vm_deallocate(task, info as usize, len as usize * size_of::<i32>());
            Ok(ticks)
        }
    }

    fn memory(&self) -> Result<Memory> {
        // SAFETY: zeroed is valid for this struct of integers, and the count
        // tells the kernel exactly how much room there is.
        let vm = unsafe {
            let mut vm: libc::vm_statistics64 = std::mem::zeroed();
            let mut count = (size_of::<libc::vm_statistics64>() / size_of::<i32>()) as u32;
            let rc = libc::host_statistics64(
                self.host_port,
                libc::HOST_VM_INFO64,
                (&raw mut vm).cast(),
                &mut count,
            );
            ensure!(rc == 0, "host_statistics64 failed ({rc})");
            vm
        };
        let bytes = |pages: u32| u64::from(pages) * self.page;
        let swap: Option<libc::xsw_usage> = sysctl(c"vm.swapusage");
        Ok(Memory {
            total: self.total_memory,
            app: bytes(vm.internal_page_count.saturating_sub(vm.purgeable_count)),
            wired: bytes(vm.wire_count),
            compressed: bytes(vm.compressor_page_count),
            swap_used: swap.map_or(0, |s| s.xsu_used),
            pressure: match sysctl::<c_int>(c"kern.memorystatus_vm_pressure_level") {
                Some(4) => Pressure::Critical,
                Some(2) => Pressure::Warning,
                _ => Pressure::Normal,
            },
        })
    }

    fn procs(&mut self, cores: &[Ticks]) -> Result<Vec<RawProc>> {
        let now = self.clock.now();
        let mut quiet = self.quiet;
        quiet.begin(now, cores.iter().map(|c| c.busy).sum::<u64>() * TICK);
        self.find_processes(now)?;
        if self.tells_gpu_use {
            let known = &mut self.known;
            let all = &mut self.gpu_ns;
            self.registry.gpu_work(|pid, ns| {
                *all += ns;
                if let Some(k) = known.get_mut(&pid) {
                    k.gpu_ns += ns;
                }
            });
        }
        let mut all = std::mem::take(&mut self.known);
        self.unsettled = false;
        let mut out = Vec::with_capacity(all.len());
        // Per coalition, how many members there are, and whether we may read one.
        let mut members: Map<u64, (usize, bool)> = Map::default();
        let mut hidden = Vec::new();
        for known in all.values_mut() {
            let key = known.entry.key;
            self.identify(known, now);
            let (mut image, mut refused) = (known.image, known.refused);
            let read = || {
                if !refused {
                    if let Some((usage, running)) = self.usage(key.pid) {
                        image = Some(running);
                        return Some(usage);
                    }
                    refused = true;
                }
                self.hidden_usage(key.pid)
            };
            let usage = quiet.read(&mut known.usage, |u| u.cpu_ns, read);
            if known.image.is_some() && image != known.image {
                known.confirmed = false; // it called `exec`; look again
            }
            (known.image, known.refused) = (image, refused);
            let fresh = known.usage.as_ref().is_some_and(|r| quiet.is_fresh(r));
            self.unsettled |= !known.confirmed;
            if let Some(id) = known.coalition {
                let (count, readable) = members.entry(id).or_default();
                *count += 1;
                *readable |= !refused;
                if refused && fresh {
                    hidden.push((out.len(), id));
                }
            }
            out.push(RawProc {
                key,
                identity: known.identity.clone(),
                usage,
                fresh,
                ended: usage.is_none() && self.ended(key.pid),
                service_disk: None,
                gpu_ns: self.tells_gpu_use.then_some(known.gpu_ns),
            });
        }
        self.known = all;
        self.quiet = quiet;
        // Nothing says how a coalition's disk use divides, but most have one member.
        for (at, id) in hidden {
            if members.get(&id) == Some(&(1, false)) {
                out[at].service_disk = self.coalitions.disk(id);
            }
        }
        Ok(out)
    }

    /// CPU times come in Mach time units: 125/3 ns each on Apple Silicon.
    /// Taking them for nanoseconds would under-report CPU about 42 times.
    fn nanoseconds(&self, ticks: u64) -> u64 {
        (u128::from(ticks) * u128::from(self.timebase.0) / u128::from(self.timebase.1)) as u64
    }

    /// What anybody may know. Disk use is not part of it.
    fn hidden_usage(&self, pid: i32) -> Option<Usage> {
        let (ticks, footprint) = self.ledgers.as_ref()?.of(pid)?;
        Some(Usage {
            cpu_ns: self.nanoseconds(ticks),
            footprint,
            disk: None,
        })
    }

    /// Whether this is a zombie: still listed, but without an account.
    fn ended(&self, pid: i32) -> bool {
        self.ledgers.as_ref().is_some_and(|l| l.has_no(pid))
    }

    /// Also says which executable is running.
    fn usage(&self, pid: i32) -> Option<(Usage, u128)> {
        // SAFETY: the buffer is the struct the V2 flavor fills in.
        let r = unsafe {
            let mut r: libc::rusage_info_v2 = std::mem::zeroed();
            if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut r).cast()) != 0 {
                return None;
            }
            r
        };

        let usage = Usage {
            cpu_ns: self.nanoseconds(r.ri_user_time + r.ri_system_time),
            footprint: r.ri_phys_footprint,
            disk: Some(Flow {
                read: r.ri_diskio_bytesread,
                written: r.ri_diskio_byteswritten,
            }),
        };
        Some((usage, u128::from_ne_bytes(r.ri_uuid)))
    }

    /// Brings `known` up to date with the processes that exist.
    fn find_processes(&mut self, now: Nanos) -> Result<()> {
        let pids = all_pids(self.pids.len())?;
        let table_due = self.table_at.is_none_or(|t| now - t >= TABLE_EVERY);
        if pids == self.pids && !table_due && !self.unsettled {
            return Ok(());
        }
        self.generation += 1;
        // A new process is looked at twice: it can be caught before its `exec`.
        let mut news = Vec::new();
        for pid in &pids {
            match self.known.get_mut(pid) {
                Some(k) if k.confirmed => k.seen = self.generation,
                _ => news.push(*pid),
            }
        }
        if table_due || news.len() > SINGLY {
            self.table_at = Some(now);
            let mut buf = std::mem::take(&mut self.buf);
            let len = all_processes(&mut buf)?;
            for k in buf[..len].as_chunks::<{ kinfo::SIZE }>().0 {
                self.found(Entry::parse(k));
            }
            self.buf = buf;
        } else {
            // One without an entry is gone again already.
            for entry in news.into_iter().filter_map(entry_of) {
                self.found(entry);
            }
        }
        let generation = self.generation;
        self.known.retain(|_, k| k.seen == generation);
        self.pids = pids;
        Ok(())
    }

    fn found(&mut self, entry: Entry) {
        let new = || Known::new(entry, &self.coalitions);
        let known = self.known.entry(entry.key.pid).or_insert_with(new);
        if known.entry.key != entry.key {
            *known = Known::new(entry, &self.coalitions); // a reused pid
        }
        known.renamed |= known.entry.comm != entry.comm;
        known.entry = entry;
        known.seen = self.generation;
    }

    /// Reads who a process is, if that is due.
    fn identify(&mut self, known: &mut Known, now: Nanos) {
        let fresh = |t| now - t < REIDENTIFY;
        if !known.renamed && known.confirmed && known.read_at.is_some_and(fresh) {
            return;
        }
        // Once per process, so the first batch does not stay in step and land
        // on a single sample every time.
        let again = !known.renamed && known.read_at.is_some();
        let ahead = if again && !known.confirmed {
            known.entry.key.pid as u64 * 37 * MS % REIDENTIFY
        } else {
            0
        };
        known.confirmed = again;
        known.renamed = false;
        known.identity = Arc::new(self.read_identity(&known.entry));
        known.read_at = Some(now - ahead);
        known.refused = false;
    }

    fn read_identity(&mut self, entry: &Entry) -> Identity {
        let pid = entry.key.pid;
        let comm = c_text(&entry.comm);
        let path = pid_path(pid);
        let args = self.args(pid);
        let responsible = self
            .responsible
            .filter(|_| path.contains(".xpc/"))
            // SAFETY: takes a pid by value and returns a pid or an error.
            .map(|f| unsafe { f(pid) })
            .filter(|&r| r > 0 && r != pid)
            .map(pid_path);
        let (group, name, detail) = describe(&Raw {
            comm: &comm,
            path: &path,
            args: &args,
            responsible: responsible.as_deref(),
            program: None,
            home: &self.home,
        });
        let user = self
            .users
            .entry(entry.uid)
            .or_insert_with(|| user_name(entry.uid).into())
            .clone();
        Identity {
            group: group.into(),
            name: name.into(),
            detail: detail.into(),
            path: clean(&path),
            user,
            ppid: entry.ppid,
        }
    }

    /// Empty for other users' processes unless we are root.
    fn args(&mut self, pid: i32) -> Vec<String> {
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut len = self.args_buf.len();
        // SAFETY: `len` is the buffer's real size and is updated to what was written.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                self.args_buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            Vec::new()
        } else {
            parse_args(&self.args_buf[..len])
        }
    }
}

/// Layout: argc, executable path, NULs up to a multiple of 8 bytes from where the
/// path began, then argc NUL-terminated strings.
fn parse_args(buf: &[u8]) -> Vec<String> {
    let Some((argc, rest)) = buf.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes(*argc).max(0) as usize;
    let Some(path_end) = rest.iter().position(|&b| b == 0) else {
        return Vec::new();
    };
    // Not the first byte that is not NUL: an empty argv[0] would be taken for
    // padding, and the count below would then reach into the environment.
    let start = (path_end + 1).next_multiple_of(8);
    if start >= rest.len() {
        return Vec::new();
    }
    // Everything after argc strings is the environment, which must not be shown.
    rest[start..]
        .split(|&b| b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
}

/// Zombies included, like the process table. `expected` is a hint.
fn all_pids(expected: usize) -> Result<Vec<i32>> {
    let mut pids = vec![0i32; (expected + 256).max(2048)];
    for _ in 0..8 {
        let room = size_of_val(&pids[..]) as c_int;
        // SAFETY: the buffer has the size we pass.
        let n = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), room) };
        ensure!(
            n > 0,
            "could not list processes: {}",
            std::io::Error::last_os_error()
        );
        // A full buffer means that some may have been left out.
        if (n as usize) < pids.len() {
            pids.truncate(n as usize);
            return Ok(pids);
        }
        pids.resize(pids.len() * 2, 0);
    }
    anyhow::bail!("the process list keeps growing")
}

fn all_processes(buf: &mut Vec<u8>) -> Result<usize> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_ALL];
    // The table can grow between asking for its size and reading it.
    for _ in 0..8 {
        let mut len = buf.len();
        // SAFETY: `len` is the buffer's real size.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 && len > 0 && len <= buf.len() {
            ensure!(
                len.is_multiple_of(kinfo::SIZE),
                "this macOS version has an unknown process table layout"
            );
            return Ok(len);
        }
        buf.resize((buf.len() * 2).max(2048 * kinfo::SIZE), 0);
    }
    anyhow::bail!(
        "could not read the process table: {}",
        std::io::Error::last_os_error()
    )
}

fn i32_at(b: &[u8], at: usize) -> i32 {
    i32::from_ne_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn start_us(k: &[u8]) -> u64 {
    let mut sec = [0; 8];
    sec.copy_from_slice(&k[kinfo::START_SEC..kinfo::START_SEC + 8]);
    u64::from_ne_bytes(sec) * 1_000_000 + i32_at(k, kinfo::START_USEC) as u64
}

fn c_text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

fn pid_path(pid: i32) -> String {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer has the size we pass.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    String::from_utf8_lossy(&buf[..n.max(0) as usize]).into_owned()
}

/// Reads a fixed-size sysctl; `None` if it is missing or has another size.
fn sysctl<T: Copy>(name: &CStr) -> Option<T> {
    let mut out = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>();
    // SAFETY: `len` is the size of `out`; it is read only when fully written.
    unsafe {
        let rc = libc::sysctlbyname(
            name.as_ptr(),
            out.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        (rc == 0 && len == size_of::<T>()).then(|| out.assume_init())
    }
}

/// Integer sysctls are 4 or 8 bytes wide depending on the name.
fn sysctl_u64(name: &CStr) -> Option<u64> {
    sysctl::<u64>(name).or_else(|| sysctl::<u32>(name).map(u64::from))
}

fn sysctl_text(name: &CStr) -> Option<String> {
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: `len` is the buffer's real size.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0).then(|| c_text(&buf[..len]))
}

/// Groups cores by speed. `hw.perflevel0` is the fastest level, and the
/// registry's cluster types rank P > M > E.
fn clusters() -> Vec<Cluster> {
    let mut kinds: Vec<(usize, Vec<usize>)> = Vec::new();
    for (id, kind) in core_kinds() {
        let rank = ["P", "M", "E"].iter().position(|k| *k == kind).unwrap_or(3);
        match kinds.iter_mut().find(|(r, _)| *r == rank) {
            Some((_, cores)) => cores.push(id),
            None => kinds.push((rank, vec![id])),
        }
    }
    kinds.sort();
    kinds
        .into_iter()
        .enumerate()
        .map(|(level, (_, mut cores))| {
            cores.sort_unstable();
            let name = CString::new(format!("hw.perflevel{level}.name"))
                .ok()
                .and_then(|n| sysctl_text(&n))
                .unwrap_or_default();
            Cluster { name, cores }
        })
        .collect()
}

fn space() -> Option<(u64, u64)> {
    // SAFETY: zeroed is valid for statfs, the path is NUL-terminated.
    unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        (libc::statfs(c"/System/Volumes/Data".as_ptr(), &mut s) == 0
            || libc::statfs(c"/".as_ptr(), &mut s) == 0)
            .then(|| {
                (
                    s.f_bavail * u64::from(s.f_bsize),
                    s.f_blocks * u64::from(s.f_bsize),
                )
            })
    }
}

/// Per-interface byte counts, unwrapped.
#[derive(Default)]
struct NetCounters {
    /// The interfaces that count, and when that was last looked up.
    physical: Vec<c_int>,
    listed_at: Option<Instant>,
    highest: Option<c_int>,
    /// Interface index → last raw reading.
    last: Map<c_int, Flow>,
    total: Flow,
}

impl NetCounters {
    /// Asks for each interface by itself. The usual list of all of them comes
    /// with every address, and takes the kernel far longer.
    fn read(&mut self) -> Option<Flow> {
        let highest = interfaces(IFMIB_SYSTEM, IFMIB_IFCOUNT, None);
        let current = |t: Instant| t.elapsed() < RELIST_INTERFACES;
        if highest != self.highest || !self.listed_at.is_some_and(current) {
            self.highest = highest;
            self.listed_at = Some(Instant::now());
            let physical = |&i: &c_int| interface(i).is_some_and(|d| is_physical(&d.name));
            self.physical = (1..=highest?).filter(physical).collect();
        }
        for &index in &self.physical {
            let Some(data) = interface(index) else {
                continue;
            };
            let now = Flow {
                read: data.data.ifi_ibytes,
                written: data.data.ifi_obytes,
            };
            if let Some(last) = self.last.insert(index, now) {
                self.total.read += advance(last.read, now.read);
                self.total.written += advance(last.written, now.written);
            }
        }
        Some(self.total)
    }
}

// From <net/if_mib.h>.
const NETLINK_GENERIC: c_int = 0;
const IFMIB_SYSTEM: c_int = 1;
const IFMIB_IFCOUNT: c_int = 1;
const IFMIB_IFDATA: c_int = 2;
const IFDATA_GENERAL: c_int = 1;

/// `struct ifmibdata`; the sysctl fails if the size is not what it expects.
#[repr(C)]
#[derive(Clone, Copy)]
struct IfMibData {
    name: [u8; libc::IF_NAMESIZE],
    flags_and_queues: [u32; 9],
    data: libc::if_data64,
}

fn interface(index: c_int) -> Option<IfMibData> {
    interfaces(IFMIB_IFDATA, index, Some(IFDATA_GENERAL))
}

/// Reads one value of the interface MIB.
fn interfaces<T: Copy>(table: c_int, row: c_int, column: Option<c_int>) -> Option<T> {
    let mut mib = [
        libc::CTL_NET,
        libc::PF_LINK,
        NETLINK_GENERIC,
        table,
        row,
        column.unwrap_or(0),
    ];
    let names = if column.is_some() { 6 } else { 5 };
    let mut out = std::mem::MaybeUninit::<T>::zeroed();
    let mut len = size_of::<T>();
    // SAFETY: `len` is the size of `out`; it is read only when fully written,
    // and only types that are valid for any bytes are asked for.
    unsafe {
        let rc = libc::sysctl(
            mib.as_mut_ptr(),
            names,
            out.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        (rc == 0 && len == size_of::<T>()).then(|| out.assume_init())
    }
}

/// VPN tunnels, bridges and VM networks carry traffic that also crosses a
/// physical interface, so only the physical ones are counted.
fn is_physical(name: &[u8]) -> bool {
    name.starts_with(b"en") || name.starts_with(b"pdp_ip")
}

/// macOS hands some processes counters cut to 32 bits, which wrap every 4 GB.
fn advance(last: u64, now: u64) -> u64 {
    if now >= last {
        now - last
    } else if last <= u64::from(u32::MAX) && last > u64::from(u32::MAX / 2) {
        now + (1 << 32) - last
    } else {
        0 // the interface was reset
    }
}

/// The process table's entry for one process.
fn entry_of(pid: i32) -> Option<Entry> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PID, pid];
    let mut buf = [0u8; kinfo::SIZE];
    let mut len = buf.len();
    // SAFETY: `len` is the buffer's real size.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == kinfo::SIZE).then(|| Entry::parse(&buf))
}

/// When the process that has this pid now was started.
pub fn started(pid: i32) -> Option<u64> {
    Some(entry_of(pid)?.key.start_us)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_stop_before_the_environment() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/bin/x\0\0x\0--flag\0SECRET=1\0");
        assert_eq!(parse_args(&b), ["x", "--flag"]);
        assert!(parse_args(&[1, 0]).is_empty());
        assert!(parse_args(b"\x01\0\0\0/bin/x\0").is_empty());
        // A program can be started with an empty name.
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/bin/xyz\0\0\0\0\0\0\0\0\0--flag\0SECRET=1\0");
        assert_eq!(parse_args(&b), ["", "--flag"]);
    }

    /// The same as above, against the layout this macOS really uses.
    #[test]
    fn the_environment_of_a_nameless_program_stays_private() {
        use std::os::unix::process::CommandExt;
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg0("")
            .args(["sys::tests::waits", "--exact", "--ignored"])
            .env_clear()
            .env("SECRET", "1")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mut c = Collector::new().unwrap();
        let args = c.args(child.id() as i32);
        child.kill().unwrap();
        child.wait().unwrap();
        let want = ["", "sys::tests::waits", "--exact", "--ignored"];
        assert_eq!(args, want);
    }

    #[test]
    fn network_counters_survive_a_32_bit_wrap_and_a_reset() {
        assert_eq!(advance(100, 250), 150);
        assert_eq!(advance(u64::from(u32::MAX) - 9, 5), 15);
        assert_eq!(advance(5_000_000_000, 10), 0);
    }

    /// Where both can be read, they have to agree, or programs of ours and of the
    /// system's could not be compared.
    #[test]
    fn ledgers_agree_with_libproc() {
        let c = Collector::new().unwrap();
        let me = std::process::id() as i32;
        let work = Instant::now();
        while work.elapsed() < Duration::from_millis(300) {
            std::hint::black_box(0);
        }
        // Other tests allocate in the meantime.
        let (ledger, libproc) = (c.hidden_usage(me).unwrap(), c.usage(me).unwrap().0);
        let ratio = |a: u64, b: u64| a as f64 / b as f64;
        let memory = ratio(ledger.footprint, libproc.footprint);
        assert!((0.8..1.25).contains(&memory), "{ledger:?} {libproc:?}");
        let cpu = ratio(ledger.cpu_ns, libproc.cpu_ns);
        assert!((0.8..1.1).contains(&cpu), "{ledger:?} {libproc:?}");
        assert!(c.usage(1).is_none() || unix::is_root());
    }

    #[test]
    fn every_process_of_the_system_has_figures() {
        let s = Collector::new().unwrap().sample().unwrap();
        for pid in [0, 1] {
            let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
            assert!(p.usage.unwrap().footprint > 0, "{pid}");
        }
        // Zombies have none, and there are few of those.
        let unknown = s.procs.iter().filter(|p| p.usage.is_none()).count();
        assert!(
            unknown * 20 < s.procs.len(),
            "{unknown} of {}",
            s.procs.len()
        );
    }

    #[test]
    fn a_zombie_has_ended_and_one_that_is_kept_from_us_has_not() {
        // What a process of somebody else's is to us, once nothing is known about it.
        let ended = |c: &mut Collector, pid: i32| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(known) = c.known.get_mut(&pid) {
                    known.refused = true;
                }
                let s = c.sample().unwrap();
                let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
                if p.usage.is_none() {
                    return p.ended;
                }
                assert!(!p.ended && Instant::now() < end, "still known");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let mut c = Collector::new().unwrap();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        assert!(ended(&mut c, child.id() as i32));
        child.wait().unwrap();
        // A macOS without ledgers would keep others from us entirely.
        c.ledgers = None;
        assert!(!ended(&mut c, std::process::id() as i32));
    }

    /// Guards the timebase conversion and the struct offsets on real hardware.
    #[test]
    fn a_busy_thread_reads_as_the_cpu_time_it_used() {
        let mut c = Collector::new().unwrap();
        assert!(!c.host().clusters.iter().any(|k| k.cores.is_empty()));
        let me = std::process::id() as i32;
        let before = (c.usage(me).unwrap().0.cpu_ns, unix::own_cpu_ns());
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(300) {
            std::hint::black_box(0);
        }
        let native = c.usage(me).unwrap().0.cpu_ns - before.0;
        let posix = unix::own_cpu_ns() - before.1;
        let off = (native as f64 / posix as f64 - 1.0).abs();
        assert!(
            off < 0.05,
            "libproc says {native} ns, getrusage says {posix} ns"
        );

        let s = c.sample().unwrap();
        let mine = s.procs.iter().find(|p| p.key.pid == me).unwrap();
        // SAFETY: no preconditions.
        assert_eq!(*mine.identity.user, user_name(unsafe { libc::getuid() }));
        // SAFETY: as above.
        assert_eq!(mine.identity.ppid, unsafe { libc::getppid() });
        let age = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            - mine.key.start_us / 1_000_000;
        assert!(age < 600);
    }
}
