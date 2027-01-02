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
use crate::identity::{clean, command, describe, place, Raw};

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
    /// As of when its usage was read.
    facts: Facts,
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
            facts: Facts::default(),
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
    wants: Wants,
    links: Links,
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
            wants: Wants::default(),
            links: Links::default(),
        })
    }

    /// From the next sample on. What each app uses costs next to nothing here, so that
    /// is always found out.
    pub fn want(&mut self, wants: Wants) {
        self.wants = wants;
    }

    pub fn host(&self) -> Host {
        let boot: Option<libc::timeval> = sysctl(c"kern.boottime");
        let boot = boot.map_or(SystemTime::now(), |tv| {
            SystemTime::UNIX_EPOCH + Duration::from_secs(tv.tv_sec as u64)
        });
        Host {
            chip: sysctl_text(c"machdep.cpu.brand_string").unwrap_or_else(|| "Mac".into()),
            clusters: clusters(),
            core_ids: Vec::new(), // which sensor belongs to which core is not known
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
        let gpu = self.registry.gpu();
        let machine = self.wants.machine.then(|| Machine {
            clock: None,
            mounts: mounts(),
            links: self.links.read(at),
            cards: gpu.iter().map(card).collect(),
        });

        Ok(Sample {
            at,
            cores,
            procs,
            memory: self.memory()?,
            load: load(),
            disk: self.registry.disk(),
            net: self.net.read(),
            gpu,
            machine,
            apps: true,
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
            let ticks = ticks(raw);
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
        let swap = sysctl(c"vm.swapusage");
        let level = sysctl(c"kern.memorystatus_vm_pressure_level");
        Ok(split(self.total_memory, self.page, &vm, swap, level))
    }

    fn procs(&mut self, cores: &[Ticks]) -> Result<Vec<RawProc>> {
        let now = self.clock.now();
        let mut quiet = self.quiet;
        let busy: u64 = cores.iter().map(|c| c.busy).sum();
        quiet.begin(now, busy * TICK, false);
        self.find_processes(now)?;
        if self.tells_gpu_use {
            let known = &mut self.known;
            let all = &mut self.gpu_ns;
            self.registry
                .gpu_work(|pid, ns| credit(known, all, pid, ns));
        }
        let mut all = std::mem::take(&mut self.known);
        self.unsettled = false;
        let mut out = Vec::with_capacity(all.len());
        let mut services = Services::default();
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
            if fresh && self.wants.machine {
                known.facts = facts(key.pid);
            }
            self.unsettled |= !known.confirmed;
            if let Some(id) = known.coalition {
                services.add(out.len(), id, refused, fresh);
            }
            out.push(RawProc {
                key,
                identity: known.identity.clone(),
                usage,
                fresh,
                ended: usage.is_none() && self.ended(key.pid),
                service_disk: None,
                gpu_ns: self.tells_gpu_use.then_some(known.gpu_ns),
                footing: Footing::Sure,
                facts: known.facts,
            });
        }
        self.known = all;
        self.quiet = quiet;
        for (at, id) in services.alone() {
            out[at].service_disk = self.coalitions.disk(id);
        }
        Ok(out)
    }

    /// What anybody may know. Disk use is not part of it.
    fn hidden_usage(&self, pid: i32) -> Option<Usage> {
        let (ticks, footprint) = self.ledgers.as_ref()?.of(pid)?;
        Some(Usage {
            cpu_ns: nanoseconds(self.timebase, ticks),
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
        let usage = used(self.timebase, &r);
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
        let file = pid_path(pid);
        let args = self.args(pid);
        let responsible = self
            .responsible
            .filter(|_| file.windows(5).any(|w| w == b".xpc/"))
            // SAFETY: takes a pid by value and returns a pid or an error.
            .map(|f| unsafe { f(pid) })
            .filter(|&r| r > 0 && r != pid)
            .map(pid_path);
        let user = self
            .users
            .entry(entry.uid)
            .or_insert_with(|| user_name(entry.uid).into())
            .clone();
        let responsible = responsible.as_deref();
        identity(
            &comm,
            &file,
            &args,
            responsible,
            &self.home,
            user,
            entry.ppid,
        )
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

/// One core after the other, how long each has been in every `CPU_STATE_*`.
fn ticks(raw: &[u32]) -> Vec<Ticks> {
    let (cores, _) = raw.as_chunks::<{ libc::CPU_STATE_MAX as usize }>();
    cores
        .iter()
        .map(|c| {
            let total: u64 = c.iter().map(|&t| u64::from(t)).sum();
            let idle = u64::from(c[libc::CPU_STATE_IDLE as usize]);
            Ticks {
                busy: total - idle,
                total,
                interrupts: 0, // part of kernel_task
            }
        })
        .collect()
}

/// `total` is in bytes, `level` what the kernel calls the memory pressure.
fn split(
    total: u64,
    page: u64,
    vm: &libc::vm_statistics64,
    swap: Option<libc::xsw_usage>,
    level: Option<c_int>,
) -> Memory {
    let bytes = |pages: u32| u64::from(pages) * page;
    Memory {
        total,
        app: bytes(vm.internal_page_count.saturating_sub(vm.purgeable_count)),
        wired: bytes(vm.wire_count),
        compressed: bytes(vm.compressor_page_count),
        swap_used: swap.map_or(0, |s| s.xsu_used),
        swap_total: swap.map_or(0, |s| s.xsu_total),
        free: bytes(vm.free_count),
        cached: bytes(vm.external_page_count),
        pressure: match level {
            Some(4) => Pressure::Critical,
            Some(2) => Pressure::Warning,
            _ => Pressure::Normal,
        },
    }
}

/// Puts what a GPU did down to a process, if we know it, and to `all` of them.
fn credit(known: &mut Map<i32, Known>, all: &mut u64, pid: i32, ns: u64) {
    *all += ns;
    if let Some(k) = known.get_mut(&pid) {
        k.gpu_ns += ns;
    }
}

/// Finds the processes that a coalition's disk use can be put down to. Nothing says
/// how that divides, but most have one member.
#[derive(Default)]
struct Services {
    /// Per coalition, how many members there are, and whether we may read one.
    members: Map<u64, (usize, bool)>,
    /// Where in the list those are that we may not read, and the coalition of each.
    hidden: Vec<(usize, u64)>,
}

impl Services {
    fn add(&mut self, at: usize, id: u64, refused: bool, fresh: bool) {
        let (count, readable) = self.members.entry(id).or_default();
        *count += 1;
        *readable |= !refused;
        if refused && fresh {
            self.hidden.push((at, id));
        }
    }

    fn alone(self) -> impl Iterator<Item = (usize, u64)> {
        let Services { members, hidden } = self;
        let alone = move |(_, id): &(usize, u64)| members.get(id) == Some(&(1, false));
        hidden.into_iter().filter(alone)
    }
}

/// CPU times come in Mach time units: 125/3 ns each on Apple Silicon.
/// Taking them for nanoseconds would under-report CPU about 42 times.
fn nanoseconds(timebase: (u64, u64), ticks: u64) -> u64 {
    (u128::from(ticks) * u128::from(timebase.0) / u128::from(timebase.1)) as u64
}

fn used(timebase: (u64, u64), r: &libc::rusage_info_v2) -> Usage {
    Usage {
        cpu_ns: nanoseconds(timebase, r.ri_user_time + r.ri_system_time),
        footprint: r.ri_phys_footprint,
        disk: Some(Flow {
            read: r.ri_diskio_bytesread,
            written: r.ri_diskio_byteswritten,
        }),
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

/// `responsible`: the file of the process that a service works for.
fn identity(
    comm: &str,
    file: &[u8],
    args: &[String],
    responsible: Option<&[u8]>,
    home: &str,
    user: Arc<str>,
    ppid: i32,
) -> Identity {
    let path = String::from_utf8_lossy(file);
    let (group, name, detail) = describe(&Raw {
        comm,
        path: &path,
        args,
        responsible: responsible.map(String::from_utf8_lossy).as_deref(),
        program: None,
        home,
    });
    Identity {
        group: group.into(),
        name: name.into(),
        detail: detail.into(),
        comm: clean(comm).into(),
        command: command(args).into(),
        path: clean(&path),
        place: place(file, responsible),
        user,
        ppid,
    }
}

/// Empty if the file is gone, among other reasons.
fn pid_path(pid: i32) -> Vec<u8> {
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer has the size we pass.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    buf[..n.max(0) as usize].to_vec()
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

fn card(gpu: &Gpu) -> Card {
    Card {
        name: "GPU".into(),
        gpu: Some(*gpu),
        ..Card::default()
    }
}

/// Nothing if the process is somebody else's.
fn facts(pid: i32) -> Facts {
    // SAFETY: zeroed is valid for this struct of integers, and its size is passed along.
    let info = unsafe {
        let mut info: libc::proc_taskallinfo = std::mem::zeroed();
        let size = size_of::<libc::proc_taskallinfo>() as c_int;
        let to = (&raw mut info).cast();
        let n = libc::proc_pidinfo(pid, libc::PROC_PIDTASKALLINFO, 0, to, size);
        (n == size).then_some(info)
    };
    let Some(info) = info else {
        return Facts::default();
    };
    Facts {
        // From <sys/proc.h>.
        state: match info.pbsd.pbi_status {
            1 => Some('I'),
            2 => Some('R'),
            3 => Some('S'),
            4 => Some('T'),
            5 => Some('Z'),
            _ => None,
        },
        threads: Some(info.ptinfo.pti_threadnum as u32),
        nice: Some(info.pbsd.pbi_nice),
        resident: Some(info.ptinfo.pti_resident_size),
    }
}

/// What a process has read and written since it was started.
pub fn flow_of(key: ProcKey) -> Option<Flow> {
    // SAFETY: the buffer is the struct the V2 flavor fills in.
    let r = unsafe {
        let mut r: libc::rusage_info_v2 = std::mem::zeroed();
        let to = (&raw mut r).cast();
        (libc::proc_pid_rusage(key.pid, libc::RUSAGE_INFO_V2, to) == 0).then_some(r)
    }?;
    if started(key.pid) != Some(key.start_us) {
        return None;
    }
    Some(Flow {
        read: r.ri_diskio_bytesread,
        written: r.ri_diskio_byteswritten,
    })
}

/// The volumes that Finder shows. The system is made of several more.
fn mounts() -> Vec<Mount> {
    // SAFETY: with no buffer it only counts them. The second call gets the size of its
    // buffer, and only as many as it says it filled in are used.
    let all: Vec<libc::statfs> = unsafe {
        let n = libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT);
        let mut all: Vec<libc::statfs> = Vec::with_capacity(n.max(0) as usize + 4);
        let room = (all.capacity() * size_of::<libc::statfs>()) as c_int;
        let n = libc::getfsstat(all.as_mut_ptr(), room, libc::MNT_NOWAIT);
        all.set_len((n.max(0) as usize).min(all.capacity()));
        all
    };
    let text = |chars: &[std::ffi::c_char]| {
        let bytes: Vec<u8> = chars.iter().map(|&c| c as u8).collect();
        c_text(&bytes)
    };
    let shown = |s: &&libc::statfs| {
        let path = text(&s.f_mntonname);
        s.f_blocks > 0 && (path == "/" || s.f_flags & libc::MNT_DONTBROWSE as u32 == 0)
    };
    let mounts = all.iter().filter(shown).map(|s| {
        let path = text(&s.f_mntonname);
        Mount {
            // The system's volume is sealed, and shares its room with this one.
            space: if path == "/" {
                space()
            } else {
                Some(free_and_total(s))
            },
            path: clean(&path).into(),
            listed: true,
            io: None,
        }
    });
    mounts.collect()
}

/// Every interface with what went through it. Unlike in `NetCounters` the counters are
/// as the system has them, as each is shown by itself.
#[derive(Default)]
struct Links {
    listed: Vec<(c_int, unix::Interface)>,
    listed_at: Option<Instant>,
}

impl Links {
    fn read(&mut self, now: Instant) -> Vec<Link> {
        let current = |t| now.saturating_duration_since(t) < RELIST_INTERFACES;
        if !self.listed_at.is_some_and(current) {
            self.listed_at = Some(now);
            let indexed = |i: unix::Interface| {
                let name = CString::new(i.name.as_str()).ok()?;
                // SAFETY: the name is NUL-terminated.
                let index = unsafe { libc::if_nametoindex(name.as_ptr()) };
                (index != 0).then_some((index as c_int, i))
            };
            self.listed = unix::interfaces().into_iter().filter_map(indexed).collect();
        }
        let links = self.listed.iter().filter_map(|(index, i)| {
            let data = interface(*index)?.data;
            Some(Link {
                name: clean(&i.name).into(),
                running: i.running,
                address: i.address.as_deref().map(Arc::from),
                flow: Flow {
                    read: data.ifi_ibytes,
                    written: data.ifi_obytes,
                },
            })
        });
        links.collect()
    }
}

fn space() -> Option<(u64, u64)> {
    // SAFETY: zeroed is valid for statfs, the path is NUL-terminated.
    unsafe {
        let mut s: libc::statfs = std::mem::zeroed();
        (libc::statfs(c"/System/Volumes/Data".as_ptr(), &mut s) == 0
            || libc::statfs(c"/".as_ptr(), &mut s) == 0)
            .then(|| free_and_total(&s))
    }
}

fn free_and_total(s: &libc::statfs) -> (u64, u64) {
    (
        s.f_bavail * u64::from(s.f_bsize),
        s.f_blocks * u64::from(s.f_bsize),
    )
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
        for at in 0..self.physical.len() {
            let index = self.physical[at];
            let Some(data) = interface(index) else {
                continue;
            };
            self.count(index, &data.data);
        }
        Some(self.total)
    }

    fn count(&mut self, index: c_int, data: &libc::if_data64) {
        let now = Flow {
            read: data.ifi_ibytes,
            written: data.ifi_obytes,
        };
        if let Some(last) = self.last.insert(index, now) {
            self.total.read += advance(last.read, now.read);
            self.total.written += advance(last.written, now.written);
        }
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
    fn a_service_has_the_name_and_the_place_of_its_app() {
        let web = b"/System/Library/Frameworks/WebKit.framework/XPCServices/com.apple.WebKit.GPU.xpc/Contents/MacOS/com.apple.WebKit.GPU";
        let app = b"/Applications/Mail.app/Contents/MacOS/Mail";
        let who = |responsible| {
            let id = identity("GPU", web, &[], responsible, "/Users/me", "me".into(), 1);
            (id.group.to_string(), id.place)
        };
        let (group, place) = who(Some(app));
        assert_eq!((&*group, &*place), ("Mail", &b"/Applications/Mail.app"[..]));
        assert_eq!(who(None).1, web);
    }

    #[test]
    fn network_counters_survive_a_32_bit_wrap_and_a_reset() {
        assert_eq!(advance(100, 250), 150);
        assert_eq!(advance(u64::from(u32::MAX) - 9, 5), 15);
        assert_eq!(advance(5_000_000_000, 10), 0);
    }

    #[test]
    fn what_came_in_is_down_and_what_went_out_is_up() {
        let data = |ibytes, obytes| {
            // SAFETY: zeroed is valid for this struct of integers.
            let mut d: libc::if_data64 = unsafe { std::mem::zeroed() };
            (d.ifi_ibytes, d.ifi_obytes) = (ibytes, obytes);
            d
        };
        let mut net = NetCounters::default();
        // What went through before we looked is not counted.
        net.count(4, &data(1_000_000, 2_000_000));
        net.count(5, &data(7_000_000, 8_000_000));
        assert_eq!(net.total, Flow::default());
        net.count(4, &data(1_000_300, 2_000_050));
        net.count(5, &data(7_004_000, 8_000_600));
        let (read, written) = (4300, 650);
        assert_eq!(net.total, Flow { read, written });
        // A tunnel's traffic also crosses one of the others.
        let counted = ["en0", "en12", "pdp_ip0", "lo0", "utun3", "bridge0", "awdl0"]
            .map(|name| is_physical(name.as_bytes()));
        assert_eq!(counted, [true, true, true, false, false, false, false]);
    }

    #[test]
    fn a_sample_has_what_the_drives_and_the_network_have_done() {
        let mut c = Collector::new().unwrap();
        // More than any machine has moved, so that one cannot pass for the other.
        let (read, written) = (1 << 60, 1 << 61);
        c.net.total = Flow { read, written };
        let s = c.sample().unwrap();
        let (disk, net) = (s.disk.unwrap(), s.net.unwrap());
        assert!(net.read >= read && net.written >= written, "{net:?}");
        // Since boot, and it did boot from something.
        assert!((1..read).contains(&disk.read), "{disk:?}");
        assert!((1..written).contains(&disk.written), "{disk:?}");
        // Every Mac has an `en0`, connected or not, and virtual ones do too.
        assert!(!c.net.last.is_empty(), "no interface was read");
    }

    #[test]
    fn a_core_is_busy_whenever_it_is_not_idle() {
        // User, system, idle, nice.
        let max = u32::MAX;
        let raw = [100, 20, 3000, 4, 0, 0, 500, 0, max, max, max, max];
        let got: Vec<_> = ticks(&raw).iter().map(|t| (t.busy, t.total)).collect();
        let max = u64::from(max);
        assert_eq!(got, [(124, 3124), (0, 500), (3 * max, 4 * max)]);
    }

    #[test]
    fn memory_is_split_as_in_activity_monitor() {
        // SAFETY: zeroed is valid for these structs of integers.
        let (mut vm, mut swap): (libc::vm_statistics64, libc::xsw_usage) =
            unsafe { std::mem::zeroed() };
        // What is not part of the answer is there to be mistaken for it.
        vm.free_count = 1_000_000;
        vm.active_count = 2_000_000;
        vm.inactive_count = 3_000_000;
        vm.speculative_count = 4_000_000;
        vm.external_page_count = 5_000_000;
        vm.total_uncompressed_pages_in_compressor = 6_000_000;
        vm.internal_page_count = 700;
        vm.purgeable_count = 50;
        vm.wire_count = 200;
        vm.compressor_page_count = 30;
        (swap.xsu_total, swap.xsu_avail, swap.xsu_used) = (4096, 3072, 1024);
        let m = split(1 << 30, 16384, &vm, Some(swap), Some(1));
        assert_eq!(m.total, 1 << 30);
        assert_eq!(m.app, 650 * 16384);
        assert_eq!(m.wired, 200 * 16384);
        assert_eq!(m.compressed, 30 * 16384);
        assert_eq!(m.used(), 880 * 16384);
        assert_eq!((m.swap_used, m.swap_total), (1024, 4096));
        assert_eq!(m.free, 1_000_000 * 16384);
        assert_eq!(m.cached, 5_000_000 * 16384);
        // The same values as `DISPATCH_MEMORYPRESSURE_NORMAL`, `_WARN` and `_CRITICAL`.
        let pressure = [1, 2, 4].map(|level| split(0, 0, &vm, None, Some(level)).pressure);
        let want = [Pressure::Normal, Pressure::Warning, Pressure::Critical];
        assert_eq!(pressure, want);
    }

    /// Only sizes that never change: everything else would have moved on by the time
    /// it is read a second time.
    #[test]
    fn memory_and_disk_are_as_large_as_they_are_elsewhere() {
        // Not a second source, as libc asks for `hw.memsize` too: this checks that the
        // size gets through unchanged.
        // SAFETY: sysconf has no preconditions.
        let [pages, page] =
            [libc::_SC_PHYS_PAGES, libc::_SC_PAGESIZE].map(|n| unsafe { libc::sysconf(n) } as u64);
        let c = Collector::new().unwrap();
        assert_eq!(c.memory().unwrap().total, pages * page);

        let (free, total) = space().unwrap();
        // Another call, which answers in bytes. (`statvfs` counts blocks in 32 bits.)
        // The answer: its own length, and the size in two halves.
        let mut answer = [0u32; 3];
        // SAFETY: zeroed is valid for attrlist, the path is NUL-terminated, and the
        // buffer has the size we pass.
        let rc = unsafe {
            let mut want: libc::attrlist = std::mem::zeroed();
            want.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
            want.volattr = libc::ATTR_VOL_INFO | libc::ATTR_VOL_SIZE;
            let (want, room) = ((&raw mut want).cast(), size_of_val(&answer));
            libc::getattrlist(c"/".as_ptr(), want, answer.as_mut_ptr().cast(), room, 0)
        };
        assert_eq!((rc, answer[0]), (0, 12));
        // The system and the user's data share all the room there is.
        assert_eq!(total, u64::from(answer[1]) | u64::from(answer[2]) << 32);
        assert!(0 < free && free < total, "{free} of {total}");
    }

    #[test]
    fn free_space_is_what_a_user_may_still_fill() {
        // SAFETY: zeroed is valid for this struct of integers and characters.
        let mut s: libc::statfs = unsafe { std::mem::zeroed() };
        (s.f_bsize, s.f_iosize) = (4096, 1 << 20);
        (s.f_blocks, s.f_bfree, s.f_bavail) = (1000, 300, 200);
        assert_eq!(free_and_total(&s), (200 * 4096, 1000 * 4096));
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
    fn a_process_has_used_what_it_did_itself_and_what_the_system_did_for_it() {
        // SAFETY: zeroed is valid for this struct of integers.
        let mut r: libc::rusage_info_v2 = unsafe { std::mem::zeroed() };
        (r.ri_user_time, r.ri_system_time) = (2400, 240);
        (r.ri_child_user_time, r.ri_child_system_time) = (1 << 40, 1 << 41);
        (r.ri_resident_size, r.ri_wired_size) = (1 << 42, 1 << 43);
        r.ri_phys_footprint = 5000;
        (r.ri_diskio_bytesread, r.ri_diskio_byteswritten) = (600, 70);
        // As on Apple Silicon.
        let u = used((125, 3), &r);
        assert_eq!((u.cpu_ns, u.footprint), (110_000, 5000));
        let (read, written) = (600, 70);
        assert_eq!(u.disk, Some(Flow { read, written }));
    }

    #[test]
    fn the_disk_use_of_a_service_is_only_put_down_to_a_process_that_is_alone_in_it() {
        let alone = |processes: &[(u64, bool, bool)]| {
            let mut services = Services::default();
            for (at, &(id, refused, fresh)) in processes.iter().enumerate() {
                services.add(at, id, refused, fresh);
            }
            services.alone().collect::<Vec<_>>()
        };
        // Two that are alone, and two that share a service.
        let hidden = [70, 80, 80, 90].map(|id| (id, true, true));
        assert_eq!(alone(&hidden), [(0, 70), (3, 90)]);
        // One of a service can be read, so what is the other's cannot be told.
        assert!(alone(&[(80, true, true), (80, false, true)]).is_empty());
        assert!(alone(&[(80, false, true), (80, true, true)]).is_empty());
        // This one says itself what it used.
        assert!(alone(&[(70, false, true)]).is_empty());
        // An old reading must not come with a new figure for the disk.
        assert!(alone(&[(70, true, false)]).is_empty());
        assert!(alone(&[(80, true, true), (80, true, false)]).is_empty());
    }

    #[test]
    fn the_parts_of_the_machine_are_there_if_they_are_wanted() {
        let mut c = Collector::new().unwrap();
        assert!(c.sample().unwrap().machine.is_none());
        c.want(Wants {
            machine: true,
            ..Wants::default()
        });
        let s = c.sample().unwrap();
        let m = s.machine.unwrap();
        let root = m.mounts.iter().find(|m| &*m.path == "/").unwrap();
        assert!(root
            .space
            .is_some_and(|(free, total)| 0 < free && free < total));
        assert!(m.links.iter().any(|l| &*l.name == "lo0"));
        let me = std::process::id() as i32;
        let mine = s.procs.iter().find(|p| p.key.pid == me).unwrap().facts;
        assert!(mine.threads > Some(0) && mine.resident > Some(1 << 20));
        assert!(mine.state.is_some() && mine.nice.is_some());
    }

    /// Most of the system's own services are one process that we may not read.
    #[test]
    fn a_sample_has_the_disk_use_of_services() {
        let s = Collector::new().unwrap().sample().unwrap();
        let known = s.procs.iter().any(|p| p.service_disk.is_some());
        // Root can read those processes themselves.
        assert!(known || unix::is_root());
    }

    #[test]
    fn work_of_the_gpu_goes_to_the_process_it_was_for() {
        let nobody = Entry::parse(&[0; kinfo::SIZE]);
        let coalitions = Coalitions::new();
        let new = |pid| (pid, Known::new(nobody, &coalitions));
        let (mut known, mut all): (Map<_, _>, _) = ([7, 8].map(new).into_iter().collect(), 0);
        // The last one is gone already. The GPU did work for it.
        for (pid, ns) in [(7, 1000), (8, 200), (7, 30), (9, 4)] {
            credit(&mut known, &mut all, pid, ns);
        }
        assert_eq!((known[&7].gpu_ns, known[&8].gpu_ns), (1030, 200));
        assert_eq!((known.len(), all), (2, 1234));
    }

    #[test]
    fn a_sample_has_what_the_gpu_did_for_each_process() {
        let mut c = Collector::new().unwrap();
        // One that has seen nothing yet takes all that was ever done for news.
        c.registry = Registry::new();
        let mut done = 0;
        Registry::new().gpu_work(|_, ns| done += ns);
        let s = c.sample().unwrap();
        assert_eq!(s.gpu_ns.is_some(), c.tells_gpu_use);
        // The GPU of a virtual Mac has done nothing, as far as it tells.
        if done > 0 {
            assert!(s.gpu_ns.unwrap() > 0);
            // `WindowServer` at least is still there.
            assert!(s.procs.iter().any(|p| p.gpu_ns.unwrap() > 0));
        }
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
