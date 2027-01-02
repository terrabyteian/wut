//! Raw measurements from the operating system.
//!
//! Everything here is a *counter or a level read at an instant*; turning
//! counters into rates is `model`'s job. Nothing in this module knows about
//! rendering, so another platform only has to provide a `Collector` that
//! fills in the same types.

use std::sync::Arc;
use std::time::{Instant, SystemTime};

use crate::identity::Identity;

#[cfg(any(target_os = "linux", test))]
mod inherit;
mod quiet;
#[cfg(any(target_os = "linux", test))]
mod sharing;
mod unix;
pub use unix::{clock_text, host_name, login, own_cpu_ns, renice, signal, signals, Pattern};

#[cfg(target_os = "macos")]
mod coalition;
#[cfg(target_os = "macos")]
mod iokit;
#[cfg(target_os = "macos")]
mod ledger;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod smc;
#[cfg(target_os = "macos")]
pub use macos::{flow_of, started, Collector};
#[cfg(target_os = "macos")]
pub use smc::Thermometer;

#[cfg(target_os = "linux")]
mod drm;
#[cfg(target_os = "linux")]
mod hwmon;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod mounts;
#[cfg(target_os = "linux")]
mod nvml;
#[cfg(target_os = "linux")]
pub use hwmon::Thermometer;
#[cfg(target_os = "linux")]
pub use linux::{flow_of, started, Collector};
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!(
    "wut has no collector for this system; see src/sys/mod.rs for what a port must provide"
);

/// What the same figure is called, or means, on each system.
pub struct Words {
    /// The parts of used memory, in the order they are drawn.
    pub memory_parts: [&'static str; 3],
    pub process_memory: &'static str,
    /// What `~` stands for.
    pub estimated: &'static str,
    pub root_hint: &'static str,
}

#[cfg(target_os = "macos")]
pub const WORDS: Words = Words {
    memory_parts: ["apps", "wired", "packed"],
    process_memory: "physical footprint, as in Activity Monitor",
    estimated: "estimated: CPU time that no visible process used",
    root_hint: "Disk use of some system processes needs sudo.",
};
#[cfg(not(target_os = "macos"))]
pub const WORDS: Words = Words {
    memory_parts: ["apps", "kernel", "packed"],
    process_memory: "without files; what forked processes share is divided",
    estimated: "estimated: CPU time of no visible process; memory not known exactly",
    root_hint: "Of other users' processes, disk use, shared memory and some GPU use need sudo.",
};

/// PIDs are reused, so a pid alone never identifies a process.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub struct ProcKey {
    pub pid: i32,
    /// Start time in microseconds since the epoch.
    pub start_us: u64,
}

/// What the screen has a use for. Finding out less is most of what makes wut cheap.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Wants {
    /// What each app uses of the GPU and the drives, and how much of its memory is its
    /// own. That takes about ten times as long as all the rest together.
    pub apps: bool,
    /// Mounted volumes, network interfaces, every graphics card and the clock.
    pub machine: bool,
    /// All that a graphics card can say about itself. Some of it takes long to answer.
    pub cards: bool,
}

impl Default for Wants {
    fn default() -> Self {
        Wants {
            apps: true,
            machine: false,
            cards: false,
        }
    }
}

/// Facts that do not change while we run.
pub struct Host {
    pub chip: String,
    pub clusters: Vec<Cluster>,
    /// By logical cpu id, the number that its temperature sensor goes by. Empty if
    /// that is not known.
    pub core_ids: Vec<u32>,
    pub boot: SystemTime,
    pub is_root: bool,
    /// Whether every process that can use the CPU is visible to us.
    pub sees_everything: bool,
    /// Whether the GPU says whom it works for.
    pub tells_gpu_use: bool,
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
    /// How long the GPU has worked for all processes together, in nanoseconds since we
    /// started. Where this is known it goes before `gpu.busy`.
    pub gpu_ns: Option<u64>,
    /// Bytes (free, total) on the volume that holds user data.
    pub space: Option<(u64, u64)>,
    pub procs: Vec<RawProc>,
    /// Only if it was asked for, see `Wants`.
    pub machine: Option<Machine>,
    /// Whether `Wants::apps` was asked for.
    pub apps: bool,
}

/// The parts of a machine one by one, where the rest of a `Sample` has their sum.
#[derive(Clone, Default, Debug)]
pub struct Machine {
    /// How fast the first core runs, in MHz.
    pub clock: Option<f64>,
    /// In the order they were mounted.
    pub mounts: Vec<Mount>,
    pub links: Vec<Link>,
    /// The same ones, in the same order, as the graphics cards of `Sensors`.
    pub cards: Vec<Card>,
}

#[derive(Clone, Debug)]
pub struct Mount {
    /// Where it is, which is what it goes by.
    pub path: Arc<str>,
    /// It is one that this machine is set up with.
    pub listed: bool,
    /// Bytes (free, total), once the volume has answered.
    pub space: Option<(u64, u64)>,
    /// Of the drive or partition that it is on, since boot.
    pub io: Option<DriveUse>,
}

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct DriveUse {
    pub flow: Flow,
    /// Milliseconds in which it had something to do.
    pub busy_ms: u64,
}

/// A network interface.
#[derive(Clone, Debug)]
pub struct Link {
    pub name: Arc<str>,
    /// It has a connection.
    pub running: bool,
    /// The first one it has, or what it is called on the wire if it has none.
    pub address: Option<Arc<str>>,
    /// Since boot.
    pub flow: Flow,
}

/// A graphics card.
#[derive(Clone, Default, Debug)]
pub struct Card {
    pub name: Arc<str>,
    pub gpu: Option<Gpu>,
    /// The most it is allowed to draw.
    pub watts_limit: Option<f64>,
    /// Only if `Wants::cards`.
    pub more: CardDetails,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct CardDetails {
    /// MHz.
    pub clock: Option<f64>,
    pub memory_clock: Option<f64>,
    /// 0 is the fastest.
    pub performance_state: Option<u32>,
    /// 0.0..=1.0, as are the next two.
    pub encoder: Option<f64>,
    pub decoder: Option<f64>,
    /// How much of the time its memory was being read or written.
    pub memory_busy: Option<f64>,
    /// Bytes per second from and to the rest of the machine.
    pub received: Option<f64>,
    pub sent: Option<f64>,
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
    pub swap_total: u64,
    /// Holds nothing at all.
    pub free: u64,
    /// Files that are kept in case somebody wants them again.
    pub cached: u64,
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
    /// It has ended, and is only listed until its parent takes note. What is not known
    /// about it is not kept from us: it has nothing any more. Can be left at `false`
    /// if `usage` is complete.
    pub ended: bool,
    /// Where `usage` leaves out the disk: what its whole service has read and
    /// written, if it is the only process of that. Others may have been before
    /// it, so not all of this is its own. Only looked up if `fresh`.
    pub service_disk: Option<Flow>,
    /// How long a GPU has worked for it, in nanoseconds since we first saw it.
    /// Read for every sample, also if the rest is not `fresh`.
    pub gpu_ns: Option<u64>,
    /// How good `usage.footprint` is.
    pub footing: Footing,
    pub facts: Facts,
}

/// What else the system says about a process. `None` is unknown.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Facts {
    /// The letter `ps` has for what it is doing.
    pub state: Option<char>,
    pub threads: Option<u32>,
    pub nice: Option<i32>,
    /// Bytes it has in memory, with all that others can have there too. Good for
    /// comparing with other monitors, not for adding up.
    pub resident: Option<u64>,
}

#[allow(dead_code)] // macOS has the exact figure of whatever it tells about
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Footing {
    Sure,
    /// It is changing a lot, or part of it can also be in the figures of others.
    Estimate,
    /// Unknown, but will be known soon. Until then it is in the figures of others. Also
    /// if nobody has asked, see `Wants::apps`.
    NotYet,
    /// Unknown, as the system does not tell.
    Refused,
}

#[derive(Clone, Copy, Debug)]
pub struct Usage {
    pub cpu_ns: u64,
    /// Memory it is responsible for; see `WORDS`, and `RawProc::footing` before use.
    pub footprint: u64,
    /// Can be refused even when the rest is not.
    pub disk: Option<Flow>,
}

/// Who is looking at the temperatures.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Audience {
    /// Nobody, but they are in the headline if something gets too hot.
    Nobody,
    /// Somebody who sees those of the processor and the graphics cards.
    Main,
    Everything,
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
pub mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    /// Something for tests to start. A program of the system's would not always do:
    /// macOS keeps the environment of those to itself, for one.
    #[test]
    #[ignore = "only waits"]
    fn waits() {
        std::thread::sleep(Duration::from_secs(10));
    }

    /// Somebody to signal: gone with the test, however that ends.
    pub struct Sleeper(Child);

    impl Sleeper {
        pub fn start() -> (Self, ProcKey) {
            let mut command = Command::new("/bin/sleep");
            let child = command.arg("60").stdout(Stdio::null()).spawn().unwrap();
            let pid = child.id() as i32;
            let sleeper = Sleeper(child);
            let start_us = started(pid).unwrap();
            (sleeper, ProcKey { pid, start_us })
        }

        pub fn runs(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }

        /// The signal that it ends by, and soon.
        #[track_caller]
        pub fn ended_by(&mut self) -> Option<i32> {
            use std::os::unix::process::ExitStatusExt;
            let end = Instant::now() + Duration::from_secs(5);
            while self.runs() {
                assert!(Instant::now() < end, "still running");
                std::thread::sleep(Duration::from_millis(5));
            }
            self.0.wait().unwrap().signal()
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// A file of its own: macOS gives one with several names the name that was looked up
    /// last, whoever did that. And made by another process, as Linux starts no program
    /// that is open for writing, which a child of another test could have inherited.
    pub fn copy_program(from: &std::path::Path, to: &std::path::Path) {
        assert!(Command::new("cp")
            .args([from, to])
            .status()
            .unwrap()
            .success());
    }

    #[test]
    fn a_path_cannot_carry_escape_sequences_to_the_screen() {
        use std::os::unix::ffi::OsStrExt;
        let me = std::env::current_exe().unwrap().canonicalize().unwrap();
        let name = format!("ev\x1b]0;x\x07il\u{200e}-{}", std::process::id());
        let evil = me.with_file_name(name);
        copy_program(&me, &evil);
        let mut child = Command::new(&evil)
            .args(["sys::tests::waits", "--exact", "--ignored"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id() as i32;
        let s = Collector::new().unwrap().sample().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        std::fs::remove_file(&evil).unwrap();
        let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
        let id = &p.identity;
        assert!(id.path.contains("ev]0;xil-"), "{:?}", id.path);
        for text in [&*id.path, &id.group, &id.name, &id.detail] {
            assert!(!text.contains(char::is_control), "{text:?}");
        }
        // Not for the screen: it tells this file from one that is named what is left.
        assert_eq!(id.place, evil.as_os_str().as_bytes());
    }

    /// Also of a program that calls itself something else.
    #[test]
    fn a_program_has_the_place_that_it_is_in() {
        use std::os::unix::{ffi::OsStrExt, process::CommandExt};
        let me = std::env::current_exe().unwrap().canonicalize().unwrap();
        let mut child = Command::new(&me)
            .arg0("/usr/bin/other")
            .args(["sys::tests::waits", "--exact", "--ignored"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let s = Collector::new().unwrap().sample().unwrap();
        let pids = [child.id() as i32, std::process::id() as i32];
        child.kill().unwrap();
        child.wait().unwrap();
        for pid in pids {
            let p = s.procs.iter().find(|p| p.key.pid == pid).unwrap();
            assert_eq!(p.identity.place, me.as_os_str().as_bytes());
        }
    }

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
