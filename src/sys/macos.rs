//! macOS collector: sysctl, Mach host statistics and libproc.

use std::ffi::{c_int, c_void, CStr, CString};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{ensure, Context, Result};

use super::coalition::Coalitions;
use super::iokit::{core_kinds, Registry};
use super::*;
use crate::fast::{Map, Set};
use crate::identity::{describe, Raw};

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
const REIDENTIFY: Duration = Duration::from_secs(30);
/// Most processes do nothing most of the time. One that has used no CPU for
/// `QUIET_AFTER` is read only every `QUIET_EVERY`, until it does. Counters are
/// cumulative, so this can delay a wake-up on screen but never lose any use.
const QUIET_AFTER: Duration = Duration::from_secs(2);
const QUIET_EVERY: Duration = Duration::from_millis(500);
const RESCAN_DRIVES: Duration = Duration::from_secs(5);

extern "C" {
    fn mach_timebase_info(info: *mut u32) -> c_int;
}

type ResponsibleFn = unsafe extern "C" fn(c_int) -> c_int;

/// The last reading of a counter that may be left alone for a while.
struct Reading<T> {
    value: T,
    read_at: Instant,
    changed_at: Instant,
}

impl<T: Copy> Reading<T> {
    /// `cpu` is what decides whether the process did anything.
    fn refresh(
        slot: &mut Option<Self>,
        now: Instant,
        cpu: fn(&T) -> u64,
        read: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        if let Some(r) = slot {
            // A little slack, or a sample arriving 1 ms early would skip two.
            let due = now - r.read_at + Duration::from_millis(20) >= QUIET_EVERY;
            if now - r.changed_at >= QUIET_AFTER && !due {
                return Some(r.value);
            }
        }
        let value = read();
        *slot = value.map(|value| Reading {
            value,
            read_at: now,
            changed_at: match slot {
                Some(r) if cpu(&r.value) == cpu(&value) => r.changed_at,
                _ => now,
            },
        });
        value
    }
}

struct Known {
    comm: [u8; kinfo::COMM_LEN],
    identity: Arc<Identity>,
    read_at: Option<Instant>,
    /// The first read can land between `fork` and `exec`, so it is repeated.
    confirmed: bool,
    /// The kernel would not report its usage. Asked again only when the
    /// identity is re-read, since a third of all processes always refuse.
    refused: bool,
    usage: Option<Reading<Usage>>,
    coalition: Option<u64>,
    seen: u64,
}

pub struct Collector {
    host_port: libc::mach_port_t,
    timebase: (u64, u64),
    page: u64,
    total_memory: u64,
    registry: Registry,
    coalitions: Coalitions,
    scanned_at: Instant,
    known: Map<ProcKey, Known>,
    users: Map<u32, Arc<str>>,
    home: String,
    totals: Map<u64, Option<Reading<Coalition>>>,
    responsible: Option<ResponsibleFn>,
    generation: u64,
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
        Ok(Collector {
            host_port,
            timebase: (tb[0].into(), tb[1].into()),
            // SAFETY: sysconf has no preconditions.
            page: unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64,
            total_memory,
            registry: Registry::new(),
            coalitions: Coalitions::new(),
            scanned_at: Instant::now(),
            known: Map::default(),
            users: Map::default(),
            home: std::env::var("HOME").unwrap_or_default(),
            totals: Map::default(),
            responsible,
            generation: 0,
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
            // SAFETY: no preconditions.
            is_root: unsafe { libc::geteuid() } == 0,
        }
    }

    pub fn sample(&mut self) -> Result<Sample> {
        if self.scanned_at.elapsed() > RESCAN_DRIVES {
            self.registry.rescan();
            self.scanned_at = Instant::now();
        }
        let at = Instant::now();
        let (procs, coalitions) = self.procs()?;
        let mut load = [0.0; 3];
        // SAFETY: room for the three values requested.
        unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
        Ok(Sample {
            at,
            cores: self.cores()?,
            procs,
            coalitions,
            memory: self.memory()?,
            load,
            disk: self.registry.disk(),
            net: self.net.read(),
            gpu: self.registry.gpu(),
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

    fn procs(&mut self) -> Result<(Vec<RawProc>, Vec<Coalition>)> {
        let mut buf = std::mem::take(&mut self.buf);
        let len = all_processes(&mut buf)?;
        self.generation += 1;
        let mut out = Vec::with_capacity(len / kinfo::SIZE);
        let mut readable = Set::default();
        let mut all = std::mem::take(&mut self.known);
        let now = Instant::now();
        for k in buf[..len].chunks_exact(kinfo::SIZE) {
            let key = ProcKey {
                pid: i32_at(k, kinfo::PID),
                start_us: start_us(k),
            };
            let known = self.identify(&mut all, key, k, now);
            let usage = if known.refused {
                None
            } else {
                Reading::refresh(&mut known.usage, now, |u| u.cpu_ns, || self.usage(key.pid))
            };
            known.refused = usage.is_none();
            if let (Some(id), Some(_)) = (known.coalition, usage) {
                readable.insert(id);
            }
            out.push(RawProc {
                key,
                identity: known.identity.clone(),
                usage,
                coalition: known.coalition,
            });
        }
        self.buf = buf;
        let generation = self.generation;
        all.retain(|_, k| k.seen == generation);
        self.known = all;

        let mut old = std::mem::take(&mut self.totals);
        for p in &mut out {
            p.coalition = p
                .coalition
                .filter(|id| p.usage.is_none() && !readable.contains(id));
            let Some(id) = p.coalition else { continue };
            let known = self.totals.contains_key(&id) || {
                let mut slot = old.remove(&id).flatten();
                let read = || {
                    let (ticks, disk) = self.coalitions.usage(id)?;
                    Some(Coalition {
                        id,
                        cpu_ns: self.nanoseconds(ticks),
                        disk,
                    })
                };
                let found = Reading::refresh(&mut slot, now, |c| c.cpu_ns, read).is_some();
                if found {
                    self.totals.insert(id, slot);
                }
                found
            };
            if !known {
                p.coalition = None;
            }
        }
        let totals = self.totals.values().flatten().map(|r| r.value).collect();
        Ok((out, totals))
    }

    /// CPU times come in Mach time units: 125/3 ns each on Apple Silicon.
    /// Taking them for nanoseconds would under-report CPU about 42 times.
    fn nanoseconds(&self, ticks: u64) -> u64 {
        (u128::from(ticks) * u128::from(self.timebase.0) / u128::from(self.timebase.1)) as u64
    }

    fn usage(&self, pid: i32) -> Option<Usage> {
        // SAFETY: the buffer is the struct the V2 flavor fills in.
        let r = unsafe {
            let mut r: libc::rusage_info_v2 = std::mem::zeroed();
            if libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V2, (&raw mut r).cast()) != 0 {
                return None;
            }
            r
        };

        Some(Usage {
            cpu_ns: self.nanoseconds(r.ri_user_time + r.ri_system_time),
            footprint: r.ri_phys_footprint,
            disk: Flow {
                read: r.ri_diskio_bytesread,
                written: r.ri_diskio_byteswritten,
            },
        })
    }

    /// Finds what we know about a process, reading it first if that is due.
    fn identify<'a>(
        &mut self,
        all: &'a mut Map<ProcKey, Known>,
        key: ProcKey,
        k: &[u8],
        now: Instant,
    ) -> &'a mut Known {
        let mut comm = [0; kinfo::COMM_LEN];
        comm.copy_from_slice(&k[kinfo::COMM..kinfo::COMM + kinfo::COMM_LEN]);
        let known = all.entry(key).or_insert_with(|| Known {
            comm,
            identity: Arc::default(),
            read_at: None,
            confirmed: false,
            refused: false,
            usage: None,
            coalition: self.coalitions.of(key.pid),
            seen: 0,
        });
        known.seen = self.generation;
        let same = known.comm == comm;
        let fresh = |t| now - t < REIDENTIFY;
        if same && known.confirmed && known.read_at.is_some_and(fresh) {
            return known;
        }
        // Once per process, so the first batch does not stay in step and land
        // on a single sample every time.
        let first_confirmation = same && !known.confirmed && known.read_at.is_some();
        let spread = REIDENTIFY.as_millis() as u64;
        let ahead = if first_confirmation {
            key.pid as u64 * 37 % spread
        } else {
            0
        };
        known.confirmed = same && known.read_at.is_some();
        known.comm = comm;
        known.identity = Arc::new(self.read_identity(key.pid, &comm, k));
        known.read_at = Some(now - Duration::from_millis(ahead));
        known.refused = false;
        known
    }

    fn read_identity(&mut self, pid: i32, comm: &[u8], k: &[u8]) -> Identity {
        let comm = c_text(comm);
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
            home: &self.home,
        });
        let uid = i32_at(k, kinfo::UID) as u32;
        let user = self
            .users
            .entry(uid)
            .or_insert_with(|| user_name(uid).into())
            .clone();
        Identity {
            group: group.into(),
            name: name.into(),
            detail: detail.into(),
            path,
            user,
            ppid: i32_at(k, kinfo::PPID),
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

/// Layout: argc, executable path, NUL padding, then argc NUL-terminated strings.
fn parse_args(buf: &[u8]) -> Vec<String> {
    let Some((argc, rest)) = buf.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = i32::from_ne_bytes(*argc).max(0) as usize;
    let Some(path_end) = rest.iter().position(|&b| b == 0) else {
        return Vec::new();
    };
    let rest = &rest[path_end..];
    let Some(start) = rest.iter().position(|&b| b != 0) else {
        return Vec::new();
    };
    // Everything after argc strings is the environment, which must not be shown.
    rest[start..]
        .split(|&b| b == 0)
        .take(argc)
        .map(|a| String::from_utf8_lossy(a).into_owned())
        .collect()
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

fn user_name(uid: u32) -> String {
    // SAFETY: only the collector thread calls getpwuid, and the name is copied
    // before anything else can overwrite the static buffer.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            uid.to_string()
        } else {
            CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
        }
    }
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
    /// Interface index → last raw reading.
    last: Map<u16, Flow>,
    /// Interface index → whether it counts. Names are slow to look up.
    physical: Map<u16, bool>,
    total: Flow,
}

impl NetCounters {
    fn read(&mut self) -> Option<Flow> {
        let mut mib = [libc::CTL_NET, libc::PF_ROUTE, 0, 0, libc::NET_RT_IFLIST2, 0];
        let mut len = 0;
        // SAFETY: the usual two-step sysctl; the first call only asks for the size.
        let buf = unsafe {
            let null = std::ptr::null_mut();
            if libc::sysctl(mib.as_mut_ptr(), 6, null, &mut len, null, 0) != 0 {
                return None;
            }
            len += 4096;
            let mut buf = vec![0u8; len];
            if libc::sysctl(
                mib.as_mut_ptr(),
                6,
                buf.as_mut_ptr().cast(),
                &mut len,
                null,
                0,
            ) != 0
            {
                return None;
            }
            buf.truncate(len);
            buf
        };
        let mut rest = &buf[..];
        while rest.len() >= 4 {
            let size = usize::from(u16::from_ne_bytes([rest[0], rest[1]]));
            if size == 0 || size > rest.len() {
                break;
            }
            let (msg, tail) = rest.split_at(size);
            rest = tail;
            if i32::from(msg[3]) != libc::RTM_IFINFO2 || size < size_of::<libc::if_msghdr2>() {
                continue;
            }
            // SAFETY: size checked above; the buffer has no alignment guarantee.
            let m = unsafe { std::ptr::read_unaligned(msg.as_ptr().cast::<libc::if_msghdr2>()) };
            if !*self
                .physical
                .entry(m.ifm_index)
                .or_insert_with(|| is_physical(m.ifm_index))
            {
                continue;
            }
            let now = Flow {
                read: m.ifm_data.ifi_ibytes,
                written: m.ifm_data.ifi_obytes,
            };
            if let Some(last) = self.last.insert(m.ifm_index, now) {
                self.total.read += advance(last.read, now.read);
                self.total.written += advance(last.written, now.written);
            }
        }
        Some(self.total)
    }
}

/// VPN tunnels, bridges and VM networks carry traffic that also crosses a
/// physical interface, so only the physical ones are counted.
fn is_physical(index: u16) -> bool {
    let mut name = [0 as libc::c_char; libc::IF_NAMESIZE];
    // SAFETY: the buffer has the required IF_NAMESIZE.
    let name = unsafe {
        if libc::if_indextoname(index.into(), name.as_mut_ptr()).is_null() {
            return false;
        }
        CStr::from_ptr(name.as_ptr()).to_string_lossy().into_owned()
    };
    name.starts_with("en") || name.starts_with("pdp_ip")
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

/// CPU time used by this process and the helpers it has waited for.
pub fn own_cpu_ns() -> u64 {
    [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN]
        .into_iter()
        .map(|who| {
            // SAFETY: zeroed is valid for rusage and the pointer is to a local.
            let r = unsafe {
                let mut r: libc::rusage = std::mem::zeroed();
                libc::getrusage(who, &mut r);
                r
            };
            [r.ru_utime, r.ru_stime]
                .iter()
                .map(|t| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1000)
                .sum::<u64>()
        })
        .sum()
}

/// Signals a process only if the pid still belongs to the process that was on screen.
pub fn signal(key: ProcKey, signal: c_int) -> Result<(), String> {
    if key.pid <= 1 {
        return Err("refusing to signal the system".into());
    }
    let mut mib = [
        libc::CTL_KERN,
        libc::KERN_PROC,
        libc::KERN_PROC_PID,
        key.pid,
    ];
    let mut buf = [0u8; kinfo::SIZE];
    let mut len = buf.len();
    // SAFETY: `len` is the buffer's real size; kill takes plain integers.
    unsafe {
        let rc = libc::sysctl(
            mib.as_mut_ptr(),
            4,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        );
        if rc != 0 || len != kinfo::SIZE || start_us(&buf) != key.start_us {
            return Err("already gone".into());
        }
        if libc::kill(key.pid, signal) != 0 {
            let e = std::io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::EPERM) => "not permitted, try sudo wut".into(),
                Some(libc::ESRCH) => "already gone".into(),
                _ => e.to_string(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args_stop_before_the_environment() {
        let mut b = 2i32.to_ne_bytes().to_vec();
        b.extend(b"/bin/x\0\0\0\0x\0--flag\0SECRET=1\0");
        assert_eq!(parse_args(&b), ["x", "--flag"]);
        assert!(parse_args(&[1, 0]).is_empty());
    }

    #[test]
    fn network_counters_survive_a_32_bit_wrap_and_a_reset() {
        assert_eq!(advance(100, 250), 150);
        assert_eq!(advance(u64::from(u32::MAX) - 9, 5), 15);
        assert_eq!(advance(5_000_000_000, 10), 0);
    }

    #[test]
    fn quiet_counters_are_read_less_often_until_they_move() {
        let t0 = Instant::now();
        let mut slot = None;
        let mut reads = 0;
        let mut at = |ms: u64, value: u64| {
            let now = t0 + Duration::from_millis(ms);
            Reading::refresh(
                &mut slot,
                now,
                |v| *v,
                || {
                    reads += 1;
                    Some(value)
                },
            );
            reads
        };
        // Still being watched closely for the first two seconds.
        assert_eq!((0..8).map(|i| at(i * 250, 5)).last(), Some(8));
        assert_eq!((at(2000, 5), at(2250, 5), at(2500, 5)), (8, 9, 9));
        // It moved: noticed at the next read, then read every time again.
        assert_eq!((at(2750, 6), at(3000, 7), at(3250, 8)), (10, 11, 12));
    }

    /// Guards the timebase conversion and the struct offsets on real hardware.
    #[test]
    fn a_busy_thread_reads_as_the_cpu_time_it_used() {
        let mut c = Collector::new().unwrap();
        let me = std::process::id() as i32;
        let before = (c.usage(me).unwrap().cpu_ns, own_cpu_ns());
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(300) {
            std::hint::black_box(0);
        }
        let native = c.usage(me).unwrap().cpu_ns - before.0;
        let posix = own_cpu_ns() - before.1;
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
