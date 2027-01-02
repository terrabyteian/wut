//! NVIDIA graphics cards on Linux. Their driver publishes nothing in /sys, but it
//! comes with a library that tells everybody. It is looked for when wut starts;
//! without it, there is no such card here as far as wut is concerned.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{Card as Seen, CardDetails, Fan, Gpu, Kind, Part, Spot};
use crate::identity::clean;

type Device = *mut c_void;
/// Every function returns 0 if it worked.
type Status = c_int;
type GetNumber = unsafe extern "C" fn(Device, *mut c_uint) -> Status;
type GetOneOf = unsafe extern "C" fn(Device, c_uint, *mut c_uint) -> Status;
type GetUtilization = unsafe extern "C" fn(Device, *mut Utilization) -> Status;
type GetProcesses = unsafe extern "C" fn(Device, *mut ProcessUse, *mut c_uint, u64) -> Status;
/// Of an encoder or decoder: how busy it is, and how often that is measured.
type GetCodec = unsafe extern "C" fn(Device, *mut c_uint, *mut c_uint) -> Status;
type GetMemory = unsafe extern "C" fn(Device, *mut MemoryInfo) -> Status;

const CORE: c_uint = 0; // NVML_TEMPERATURE_GPU
const GRAPHICS: c_uint = 0; // NVML_CLOCK_GRAPHICS
const MEMORY: c_uint = 2; // NVML_CLOCK_MEM
const SENT: c_uint = 0; // NVML_PCIE_UTIL_TX_BYTES
const RECEIVED: c_uint = 1; // NVML_PCIE_UTIL_RX_BYTES
const SLOWS_DOWN_AT: c_uint = 1; // NVML_TEMPERATURE_THRESHOLD_SLOWDOWN
const NOT_FOUND: Status = 6; // no process used it lately
const BUFFER_TOO_SMALL: Status = 7;
/// The longest that a card takes from one of its own samples to the next.
const SAMPLE: Duration = Duration::from_secs(1);
const NVIDIA: &str = "0x10de";

#[repr(C)]
#[derive(Default)]
struct Utilization {
    gpu: c_uint,
    memory: c_uint,
}

#[repr(C)]
#[derive(Default)]
struct MemoryInfo {
    total: u64,
    free: u64,
    used: u64,
}

/// `nvmlProcessUtilizationSample_t`: percentages of a card's last sample period.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessUse {
    pid: c_uint,
    /// Microseconds.
    at: u64,
    core: c_uint,
    memory: c_uint,
    encoder: c_uint,
    decoder: c_uint,
}

/// Whom a card works for. It says how busy it is with each process, not for how long
/// it has been, so that is added up here.
#[derive(Default)]
struct Clients {
    /// 0.0..=1.0 of the card, by pid.
    shares: Vec<(i32, f64)>,
    /// The time of the newest sample, by the card's own account.
    newest: u64,
    heard_at: Option<Instant>,
    read_at: Option<Instant>,
}

impl Clients {
    fn hear(&mut self, samples: &[ProcessUse], now: Instant) {
        let news = || samples.iter().filter(|s| s.at > self.newest);
        if let Some(newest) = news().map(|s| s.at).max() {
            let mut shares: Vec<(i32, f64)> = Vec::new();
            for s in news() {
                let latest = samples.iter().filter(|o| o.pid == s.pid).map(|o| o.at);
                // Parts that work side by side: the busiest one says how busy it was.
                let share = s.core.max(s.encoder).max(s.decoder);
                if latest.max() == Some(s.at) && share <= 100 {
                    shares.push((s.pid as i32, f64::from(share) / 100.0));
                }
            }
            (self.shares, self.newest, self.heard_at) = (shares, newest, Some(now));
        } else if self.heard_at.is_none_or(|t| now - t > SAMPLE) {
            self.shares.clear(); // it has nothing to do any more
        }
    }

    /// Pids, and for how many nanoseconds the card worked for them since the last time.
    fn work(&mut self, now: Instant) -> impl Iterator<Item = (i32, u64)> + '_ {
        let since = self
            .read_at
            .replace(now)
            .map_or(Duration::ZERO, |t| now - t);
        let ns = since.as_nanos() as f64;
        self.shares
            .iter()
            .map(move |(pid, s)| (*pid, (s * ns) as u64))
    }
}

/// The functions keep the names they have in nvml.h.
pub struct Nvml {
    cards: Vec<Card>,
    utilization: GetUtilization,
    /// Missing in old drivers, and not for every card.
    processes: Option<GetProcesses>,
    samples: Vec<ProcessUse>,
    memory: GetMemory,
    temperature: GetOneOf,
    power: GetNumber,
    fan: GetNumber,
    details: Details,
}

/// What not every driver has a function for, and not every card an answer to.
struct Details {
    clock: Option<GetOneOf>,
    state: Option<GetNumber>,
    encoder: Option<GetCodec>,
    decoder: Option<GetCodec>,
    traffic: Option<GetOneOf>,
}

// SAFETY: nvml.h promises that every function may be called from any thread, and a
// device is only a name for the library to look up.
unsafe impl Send for Nvml {}

struct Card {
    device: Device,
    name: Arc<str>,
    fan: Arc<str>,
    limit: Option<f64>,
    watts_limit: Option<f64>,
    clients: Clients,
}

/// A number that a function writes, if it says that it did. There can be no such function.
fn ask<S: Into<Option<Status>>>(call: impl FnOnce(*mut c_uint) -> S) -> Option<f64> {
    let mut value = 0;
    (call(&mut value).into() == Some(0)).then(|| f64::from(value))
}

/// Asking a laptop's sleeping card how it is would wake it, and keep it awake.
fn asleep(sys: &Path) -> bool {
    let read = |path: &Path| fs::read_to_string(path).unwrap_or_default();
    let devices = fs::read_dir(sys.join("bus/pci/devices"));
    let mut cards = devices
        .into_iter()
        .flatten()
        .flatten()
        .map(|d| d.path())
        .filter(|d| read(&d.join("vendor")).trim() == NVIDIA)
        // Display controllers; their sound output is a device of its own.
        .filter(|d| read(&d.join("class")).starts_with("0x03"))
        .peekable();
    cards.peek().is_some()
        && cards.all(|d| read(&d.join("power/runtime_status")).trim() == "suspended")
}

impl Nvml {
    pub fn open() -> Option<Self> {
        if asleep(Path::new("/sys")) {
            return None;
        }
        Nvml::load(c"libnvidia-ml.so.1")
    }

    fn load(library: &CStr) -> Option<Self> {
        // SAFETY: a NUL-terminated name. The library is never closed, so what is
        // found in it stays valid.
        let library = unsafe { libc::dlopen(library.as_ptr(), libc::RTLD_NOW) };
        if library.is_null() {
            return None;
        }
        let find = |name: &CStr| {
            // SAFETY: an open library and a NUL-terminated name.
            let f = unsafe { libc::dlsym(library, name.as_ptr()) };
            (!f.is_null()).then_some(f)
        };
        // SAFETY: each type is the one nvml.h declares for that name.
        unsafe {
            use std::mem::transmute;
            type Name = unsafe extern "C" fn(Device, *mut c_char, c_uint) -> Status;
            type ByIndex = unsafe extern "C" fn(c_uint, *mut Device) -> Status;
            let init: unsafe extern "C" fn() -> Status = transmute(find(c"nvmlInit_v2")?);
            let count: unsafe extern "C" fn(*mut c_uint) -> Status =
                transmute(find(c"nvmlDeviceGetCount_v2")?);
            let by_index: ByIndex = transmute(find(c"nvmlDeviceGetHandleByIndex_v2")?);
            let name_of: Name = transmute(find(c"nvmlDeviceGetName")?);
            let threshold: GetOneOf = transmute(find(c"nvmlDeviceGetTemperatureThreshold")?);
            let mut nvml = Nvml {
                cards: Vec::new(),
                utilization: transmute::<*mut c_void, GetUtilization>(find(
                    c"nvmlDeviceGetUtilizationRates",
                )?),
                processes: find(c"nvmlDeviceGetProcessUtilization")
                    .map(|f| transmute::<*mut c_void, GetProcesses>(f)),
                samples: vec![ProcessUse::default(); 64],
                memory: transmute::<*mut c_void, GetMemory>(find(c"nvmlDeviceGetMemoryInfo")?),
                temperature: transmute::<*mut c_void, GetOneOf>(find(c"nvmlDeviceGetTemperature")?),
                power: transmute::<*mut c_void, GetNumber>(find(c"nvmlDeviceGetPowerUsage")?),
                fan: transmute::<*mut c_void, GetNumber>(find(c"nvmlDeviceGetFanSpeed")?),
                details: Details {
                    clock: find(c"nvmlDeviceGetClockInfo")
                        .map(|f| transmute::<*mut c_void, GetOneOf>(f)),
                    state: find(c"nvmlDeviceGetPerformanceState")
                        .map(|f| transmute::<*mut c_void, GetNumber>(f)),
                    encoder: find(c"nvmlDeviceGetEncoderUtilization")
                        .map(|f| transmute::<*mut c_void, GetCodec>(f)),
                    decoder: find(c"nvmlDeviceGetDecoderUtilization")
                        .map(|f| transmute::<*mut c_void, GetCodec>(f)),
                    traffic: find(c"nvmlDeviceGetPcieThroughput")
                        .map(|f| transmute::<*mut c_void, GetOneOf>(f)),
                },
            };
            let allowed = find(c"nvmlDeviceGetPowerManagementLimit")
                .map(|f| transmute::<*mut c_void, GetNumber>(f));
            if init() != 0 {
                return None;
            }
            for i in 0..ask(|n| count(n))? as c_uint {
                let mut device = std::ptr::null_mut();
                if by_index(i, &mut device) != 0 {
                    continue;
                }
                let mut text = [0 as c_char; 96];
                let named = name_of(device, text.as_mut_ptr(), text.len() as c_uint - 1) == 0;
                let name = CStr::from_ptr(text.as_ptr()).to_string_lossy();
                let mut name = match clean(name.trim_start_matches("NVIDIA ")) {
                    n if named && !n.is_empty() => n,
                    _ => "NVIDIA GPU".into(),
                };
                let twin = nvml.cards.iter().any(|c| *c.name == *name);
                if twin {
                    name = format!("{name} {}", i + 1);
                }
                nvml.cards.push(Card {
                    device,
                    fan: if i == 0 {
                        "GPU fan".into()
                    } else {
                        format!("GPU {} fan", i + 1).into()
                    },
                    name: name.into(),
                    limit: ask(|n| threshold(device, SLOWS_DOWN_AT, n)).filter(|l| *l > 0.0),
                    watts_limit: allowed
                        .and_then(|f| ask(|n| f(device, n)))
                        .map(|mw| mw / 1000.0),
                    clients: Clients::default(),
                });
            }
            (!nvml.cards.is_empty()).then_some(nvml)
        }
    }

    /// Hands `add` pids, and for how many nanoseconds a card has worked for them since
    /// the last time. Returns whether any card tells.
    pub fn work(&mut self, mut add: impl FnMut(i32, u64)) -> bool {
        let Some(ask) = self.processes else {
            return false;
        };
        let mut told = false;
        for card in &mut self.cards {
            let mut count;
            let status = loop {
                count = self.samples.len() as c_uint;
                let (to, newest) = (self.samples.as_mut_ptr(), card.clients.newest);
                // SAFETY: a device the library gave us, and room for `count` structs
                // of the declared layout.
                let status = unsafe { ask(card.device, to, &mut count, newest) };
                if status != BUFFER_TOO_SMALL || self.samples.len() >= 4096 {
                    break status;
                }
                let room = self.samples.len() * 2;
                self.samples.resize(room, ProcessUse::default());
            };
            let samples = match status {
                0 => &self.samples[..(count as usize).min(self.samples.len())],
                NOT_FOUND => &[],
                _ => continue,
            };
            told = true;
            let now = Instant::now();
            card.clients.hear(samples, now);
            card.clients.work(now).for_each(|(pid, ns)| add(pid, ns));
        }
        told
    }

    /// Every card. `first` is what `gpu` has said about the first one.
    pub fn cards(&self, first: Option<Gpu>, in_detail: bool) -> Vec<Seen> {
        let one = |(i, c): (usize, &Card)| Seen {
            name: c.name.clone(),
            gpu: if i == 0 { first } else { self.gpu(i) },
            watts_limit: c.watts_limit,
            more: match in_detail {
                true => self.details(c.device),
                false => CardDetails::default(),
            },
        };
        self.cards.iter().enumerate().map(one).collect()
    }

    fn details(&self, device: Device) -> CardDetails {
        let d = &self.details;
        // SAFETY: here and below, a device the library gave us; it writes one number, or
        // two in the case of a codec.
        let one_of = |f: Option<GetOneOf>, which| ask(|n| unsafe { Some((f?)(device, which, n)) });
        let codec = |f: Option<GetCodec>| {
            let mut period = 0;
            Some(ask(|n| unsafe { Some((f?)(device, n, &mut period)) })? / 100.0)
        };
        let mut busy = Utilization::default();
        // SAFETY: as above, and a struct of the declared layout.
        let known = unsafe { (self.utilization)(device, &mut busy) == 0 };
        // In KB per second. The card counts for 20 ms before it answers.
        let traffic = |which| Some(one_of(d.traffic, which)? * 1024.0);
        CardDetails {
            clock: one_of(d.clock, GRAPHICS),
            memory_clock: one_of(d.clock, MEMORY),
            // SAFETY: as above. 32 is "unknown".
            performance_state: ask(|n| unsafe { Some((d.state?)(device, n)) })
                .filter(|s| *s < 16.0)
                .map(|s| s as u32),
            encoder: codec(d.encoder),
            decoder: codec(d.decoder),
            memory_busy: known.then(|| f64::from(busy.memory) / 100.0),
            received: traffic(RECEIVED),
            sent: traffic(SENT),
        }
    }

    /// How busy a card is.
    pub fn gpu(&self, which: usize) -> Option<Gpu> {
        let device = self.cards.get(which)?.device;
        let (mut busy, mut memory) = (Utilization::default(), MemoryInfo::default());
        // SAFETY: a device the library gave us, and structs of the declared layout.
        let known = unsafe {
            ((self.utilization)(device, &mut busy) == 0)
                .then(|| (self.memory)(device, &mut memory) == 0)?
        };
        Some(Gpu {
            busy: (f64::from(busy.gpu) / 100.0).min(1.0),
            memory: memory.used,
            memory_total: known.then_some(memory.total),
        })
    }

    pub fn parts(&self) -> impl Iterator<Item = Part> + '_ {
        self.cards.iter().filter_map(|c| {
            // SAFETY: a device the library gave us; it writes one number.
            let celsius = ask(|n| unsafe { (self.temperature)(c.device, CORE, n) })?;
            // SAFETY: as above. In milliwatts.
            let power = ask(|n| unsafe { (self.power)(c.device, n) });
            Some(Part {
                kind: Kind::Gpu,
                name: c.name.clone(),
                sensors: vec![Spot {
                    name: "core".into(),
                    celsius,
                    limit: c.limit,
                }],
                watts: power.map(|p| p / 1000.0),
            })
        })
    }

    /// Cards that are cooled by water or by the server they are in have none.
    pub fn fans(&self) -> impl Iterator<Item = Fan> + '_ {
        self.cards.iter().filter_map(|c| {
            // SAFETY: as above. In percent of full speed.
            let speed = ask(|n| unsafe { (self.fan)(c.device, n) })?;
            Some(Fan {
                name: c.fan.clone(),
                rpm: None,
                speed: Some(speed / 100.0),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_machine_without_the_library_has_no_such_card() {
        assert!(Nvml::load(c"libwut-has-no-such-library.so").is_none());
    }

    #[test]
    fn shares_of_a_card_add_up_to_time() {
        let used = |pid, at, core, encoder| ProcessUse {
            pid,
            at,
            core,
            encoder,
            ..ProcessUse::default()
        };
        let (mut c, start) = (Clients::default(), Instant::now());
        let mut at = |ms: u64, samples: &[ProcessUse]| {
            let now = start + Duration::from_millis(ms);
            c.hear(samples, now);
            let work = c
                .work(now)
                .map(|(pid, ns)| (pid, (ns + 500_000) / 1_000_000));
            work.collect::<Vec<_>>()
        };
        assert_eq!(at(0, &[used(5, 10, 50, 0)]), [(5, 0)]);
        // Nothing new yet, so it is taken to go on. That can be the old sample again.
        assert_eq!(at(200, &[]), [(5, 100)]);
        assert_eq!(at(400, &[used(5, 10, 50, 0)]), [(5, 100)]);
        // Of two, the later one; one that is not a percentage is none.
        let new = [
            used(5, 20, 90, 0),
            used(5, 30, 10, 40),
            used(6, 30, 4000, 0),
        ];
        assert_eq!(at(600, &new), [(5, 80)]);
        assert_eq!(at(1600, &[]), [(5, 400)]);
        assert_eq!(at(1700, &[]), []);
    }

    #[test]
    fn a_sleeping_card_is_left_alone() {
        let root = std::env::temp_dir().join(format!("wut-pci-{}", std::process::id()));
        let card = root.join("bus/pci/devices/0000:01:00.0");
        fs::create_dir_all(card.join("power")).unwrap();
        fs::write(card.join("vendor"), "0x10de\n").unwrap();
        fs::write(card.join("class"), "0x030000\n").unwrap();
        let state = |s: &str| fs::write(card.join("power/runtime_status"), s).unwrap();
        state("suspended\n");
        let sleeping = asleep(&root);
        state("active\n");
        let active = asleep(&root);
        fs::remove_dir_all(&root).unwrap();
        assert_eq!((sleeping, active), (true, false));
        assert!(!asleep(Path::new("/nonexistent")));
    }
}
