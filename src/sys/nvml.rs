//! NVIDIA graphics cards on Linux. Their driver publishes nothing in /sys, but it
//! comes with a library that tells everybody. It is looked for when wut starts;
//! without it, there is no such card here as far as wut is concerned.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr};
use std::fs;
use std::path::Path;
use std::sync::Arc;

use super::{Fan, Gpu, Kind, Part, Spot};
use crate::identity::clean;

type Device = *mut c_void;
/// Every function returns 0 if it worked.
type Status = c_int;
type GetNumber = unsafe extern "C" fn(Device, *mut c_uint) -> Status;
type GetOneOf = unsafe extern "C" fn(Device, c_uint, *mut c_uint) -> Status;
type GetUtilization = unsafe extern "C" fn(Device, *mut Utilization) -> Status;
type GetMemory = unsafe extern "C" fn(Device, *mut MemoryInfo) -> Status;

const CORE: c_uint = 0; // NVML_TEMPERATURE_GPU
const SLOWS_DOWN_AT: c_uint = 1; // NVML_TEMPERATURE_THRESHOLD_SLOWDOWN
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

/// The functions keep the names they have in nvml.h.
pub struct Nvml {
    cards: Vec<Card>,
    utilization: GetUtilization,
    memory: GetMemory,
    temperature: GetOneOf,
    power: GetNumber,
    fan: GetNumber,
}

// SAFETY: nvml.h promises that every function may be called from any thread, and a
// device is only a name for the library to look up.
unsafe impl Send for Nvml {}

struct Card {
    device: Device,
    name: Arc<str>,
    fan: Arc<str>,
    limit: Option<f64>,
}

/// A number that a function writes, if it says that it did.
fn ask(call: impl FnOnce(*mut c_uint) -> Status) -> Option<f64> {
    let mut value = 0;
    (call(&mut value) == 0).then(|| f64::from(value))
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
                memory: transmute::<*mut c_void, GetMemory>(find(c"nvmlDeviceGetMemoryInfo")?),
                temperature: transmute::<*mut c_void, GetOneOf>(find(c"nvmlDeviceGetTemperature")?),
                power: transmute::<*mut c_void, GetNumber>(find(c"nvmlDeviceGetPowerUsage")?),
                fan: transmute::<*mut c_void, GetNumber>(find(c"nvmlDeviceGetFanSpeed")?),
            };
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
                });
            }
            (!nvml.cards.is_empty()).then_some(nvml)
        }
    }

    /// How busy the first card is.
    pub fn gpu(&self) -> Option<Gpu> {
        let device = self.cards.first()?.device;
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
