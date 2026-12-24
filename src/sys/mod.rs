//! Raw measurements from the operating system.
//!
//! Everything here is a *counter or a level read at an instant*; turning
//! counters into rates is `model`'s job. Nothing in this module knows about
//! rendering, so another platform only has to provide a `Collector` that
//! fills in the same types.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::fast::Map;
use crate::identity::Identity;

mod quiet;
mod unix;
pub use unix::{own_cpu_ns, signal};

#[cfg(target_os = "macos")]
mod coalition;
#[cfg(target_os = "macos")]
pub mod helper;
#[cfg(target_os = "macos")]
mod iokit;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod smc;
#[cfg(target_os = "macos")]
pub use macos::{started, Collector};
#[cfg(target_os = "macos")]
pub use smc::Thermometer;

#[cfg(target_os = "linux")]
mod hwmon;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod nvml;
#[cfg(target_os = "linux")]
pub use hwmon::Thermometer;
#[cfg(target_os = "linux")]
pub use linux::{started, Collector};
/// Linux answers everything itself, so there is nobody to ask for help.
#[cfg(target_os = "linux")]
pub mod helper {
    pub fn watch_top(_every: u32, _emit: impl Fn(super::TopReading) -> bool) {}
    pub fn stop() {}
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!(
    "wut has no collector for this system; see src/sys/mod.rs for what a port must provide"
);

/// What the same figure is called, or means, on each system.
pub struct Words {
    /// The parts of used memory, in the order they are drawn.
    pub memory_parts: [&'static str; 3],
    pub process_memory: &'static str,
    pub root_hint: &'static str,
}

#[cfg(target_os = "macos")]
pub const WORDS: Words = Words {
    memory_parts: ["apps", "wired", "packed"],
    process_memory: "physical footprint, as in Activity Monitor",
    root_hint: "Memory of system processes updates every 10 s, or live with sudo.",
};
#[cfg(not(target_os = "macos"))]
pub const WORDS: Words = Words {
    memory_parts: ["apps", "kernel", "packed"],
    process_memory: "resident minus shared, so that apps add up",
    root_hint: "Disk use of other users' processes needs sudo.",
};

/// One report from `top`, by pid.
pub struct TopReading {
    /// Physical footprint in bytes.
    pub memory: Map<i32, u64>,
    /// Cores used since the previous report; empty in the first one.
    pub cpu: Map<i32, f64>,
}

/// PIDs are reused, so a pid alone never identifies a process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct ProcKey {
    pub pid: i32,
    /// Start time in microseconds since the epoch.
    pub start_us: u64,
}

/// Facts that do not change while we run.
pub struct Host {
    pub chip: String,
    pub clusters: Vec<Cluster>,
    pub boot: SystemTime,
    pub is_root: bool,
    /// Whether every process that can use the CPU is visible to us.
    pub sees_everything: bool,
}

/// Cores of one kind, fastest kind first.
pub struct Cluster {
    pub name: String,
    pub cores: Vec<usize>,
}

pub struct Sample {
    pub at: Instant,
    pub cores: Vec<Ticks>,
    pub memory: Memory,
    pub load: [f64; 3],
    /// Bytes read / written by physical drives since boot.
    pub disk: Option<Flow>,
    /// Bytes received / sent by physical network interfaces since boot.
    pub net: Option<Flow>,
    pub gpu: Option<Gpu>,
    /// Bytes (free, total) on the volume that holds user data.
    pub space: Option<(u64, u64)>,
    pub procs: Vec<RawProc>,
    /// Totals for the coalitions that `RawProc::coalition` refers to.
    pub coalitions: Vec<Coalition>,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Ticks {
    pub busy: u64,
    pub total: u64,
    /// The part of `busy` that belongs to no process.
    pub interrupts: u64,
}

#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Flow {
    pub read: u64,
    pub written: u64,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct Gpu {
    /// 0.0..=1.0
    pub busy: f64,
    /// In use, of `memory_total` where the card has memory of its own.
    pub memory: u64,
    pub memory_total: Option<u64>,
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub enum Pressure {
    #[default]
    Normal,
    Warning,
    Critical,
}

/// Physical memory in bytes, split the way Activity Monitor splits it.
#[derive(Clone, Copy, Default, Debug)]
pub struct Memory {
    pub total: u64,
    /// Memory apps allocated and the kernel cannot simply drop.
    pub app: u64,
    pub wired: u64,
    /// What the compressor occupies, not what it holds.
    pub compressed: u64,
    pub swap_used: u64,
    pub pressure: Pressure,
}

impl Memory {
    pub fn used(&self) -> u64 {
        self.app + self.wired + self.compressed
    }
    /// Free plus file cache the kernel gives back on demand.
    pub fn available(&self) -> u64 {
        self.total.saturating_sub(self.used())
    }
}

pub struct RawProc {
    pub key: ProcKey,
    pub identity: Arc<Identity>,
    /// `None` when the kernel refuses to tell us, which is not the same as 0.
    pub usage: Option<Usage>,
    /// `usage` was read for this sample. If not, it repeats an earlier one,
    /// because the process has been idle.
    pub fresh: bool,
    /// Where to look instead when `usage` is refused. Only set when every
    /// member is refused, so the total speaks for nobody we can already see.
    pub coalition: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Usage {
    pub cpu_ns: u64,
    /// Memory that would come back if the process quit; see `WORDS`.
    pub footprint: u64,
    /// Can be refused even when the rest is not.
    pub disk: Option<Flow>,
}

/// What a group of processes used together, exited members included.
#[derive(Clone, Copy, Debug)]
pub struct Coalition {
    pub id: u64,
    /// As in `RawProc`.
    pub fresh: bool,
    pub cpu_ns: u64,
    pub disk: Flow,
}

/// What the temperature sensors say, read by a `Thermometer`. That is a thread of
/// its own: a sensor can take tens of milliseconds to answer, which a sample of
/// everything else must not wait for.
#[derive(Clone, Default, Debug)]
pub struct Sensors {
    /// Names are unique, and stay the same from one reading to the next.
    pub parts: Vec<Part>,
    pub fans: Vec<Fan>,
    /// What the whole machine draws, only if that is measured.
    pub watts: Option<f64>,
    /// What cannot be read here and what would help, as one sentence for the user.
    pub missing: Option<&'static str>,
}

/// Kinds of parts, in the order they are listed.
#[allow(dead_code)] // no system has something to say about all of them
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    Cpu,
    /// The first one listed is the one `Sample::gpu` is about.
    Gpu,
    Memory,
    Drive,
    Board,
    Network,
    Battery,
    Other,
}

/// Something you could point at inside the machine.
#[derive(Clone, Debug)]
pub struct Part {
    pub kind: Kind,
    /// As its owner would call it: "Samsung 990 PRO", not "nvme0".
    pub name: Arc<str>,
    /// At least one.
    pub sensors: Vec<Spot>,
    pub watts: Option<f64>,
}

#[derive(Clone, Debug)]
pub struct Spot {
    /// Unique within its part.
    pub name: Arc<str>,
    pub celsius: f64,
    /// Where the part slows itself down or shuts off because of this sensor, as
    /// it reports that itself. Two sensors of a part can have different ones.
    pub limit: Option<f64>,
}

impl Part {
    /// The sensor that speaks for the part: the one closest to its own limit, or
    /// if none has a limit, the hottest.
    pub fn speaker(&self) -> Option<&Spot> {
        let room = |s: &Spot| s.limit.map_or(f64::INFINITY, |l| l - s.celsius);
        self.sensors.iter().min_by(|a, b| {
            let hotter = b.celsius.total_cmp(&a.celsius);
            room(a).total_cmp(&room(b)).then(hotter)
        })
    }
}

#[derive(Clone, Debug)]
pub struct Fan {
    pub name: Arc<str>,
    /// 0 is a fan that stands still, which many do when it is cool.
    pub rpm: Option<f64>,
    /// 0.0..=1.0 of its full speed, if that is known.
    pub speed: Option<f64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    /// The collectors skip whatever they believe has not changed. This is what
    /// they must not miss.
    #[test]
    fn a_process_is_found_followed_through_exec_and_forgotten() {
        let mut c = Collector::new().unwrap();
        for _ in 0..3 {
            c.sample().unwrap(); // everybody else is old news by now
        }
        let mut child = Command::new("/bin/sh")
            .args(["-c", "read x; exec sleep 60"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let mut look = || {
            std::thread::sleep(Duration::from_millis(100));
            let s = c.sample().unwrap();
            let p = s.procs.into_iter().find(|p| p.key.pid == pid)?;
            assert_eq!(Some(p.key.start_us), started(pid));
            assert!(p.usage.is_some());
            Some(p.identity.name.to_string())
        };
        let before = look().expect("a new process is seen at once");
        assert_ne!(before, "sleep");
        assert_eq!(look(), Some(before));

        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        // Seen by one sample, looked up by the next.
        let names = [look(), look(), look()];
        assert_eq!(names[2].as_deref(), Some("sleep"), "{names:?}");

        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(look(), None);
    }
}
