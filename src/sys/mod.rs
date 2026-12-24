//! Raw measurements from the operating system.
//!
//! Everything here is a *counter or a level read at an instant*; turning
//! counters into rates is `model`'s job. Nothing in this module knows about
//! rendering, so another platform only has to provide a `Collector` that
//! fills in the same types.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::identity::Identity;

#[cfg(target_os = "macos")]
mod coalition;
#[cfg(target_os = "macos")]
pub mod helper;
#[cfg(target_os = "macos")]
mod iokit;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use helper::TopReading;
#[cfg(target_os = "macos")]
pub use macos::{own_cpu_ns, signal, Collector};

#[cfg(not(target_os = "macos"))]
compile_error!(
    "wut only has a macOS collector so far; see src/sys/mod.rs for what a port must provide"
);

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
    pub memory: u64,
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
    /// Where to look instead when `usage` is refused. Only set when every
    /// member is refused, so the total speaks for nobody we can already see.
    pub coalition: Option<u64>,
}

#[derive(Clone, Copy, Debug)]
pub struct Usage {
    pub cpu_ns: u64,
    /// Physical footprint, the number Activity Monitor calls "Memory".
    pub footprint: u64,
    pub disk: Flow,
}

/// What a group of processes used together, exited members included.
#[derive(Clone, Copy, Debug)]
pub struct Coalition {
    pub id: u64,
    pub cpu_ns: u64,
    pub disk: Flow,
}
