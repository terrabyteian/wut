//! Temperatures, fans and power on a Mac: the System Management Controller, which
//! answers anybody.
//!
//! It knows its sensors by four letters that Apple does not document and that
//! change from chip to chip. What holds is the start of the name, checked on an M5
//! Pro by loading one part at a time. Which core a sensor sits on is not known,
//! so that is not claimed either.

use std::ffi::{c_char, c_void};
use std::sync::Arc;

use super::{Audience, Fan, Kind, Part, Sensors, Spot};

const KERNEL_INDEX: u32 = 2; // the one method that takes an `Exchange`
const READ: u8 = 5;
const KEY_AT: u8 = 8;
const KEY_INFO: u8 = 9;
const FLOAT: u32 = u32::from_be_bytes(*b"flt ");
/// A sensor in a part that is switched off reports 0 or nonsense.
const PLAUSIBLE: std::ops::Range<f64> = 5.0..130.0;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingService(port: u32, matching: *mut c_void) -> u32;
    fn IOServiceOpen(service: u32, task: u32, kind: u32, connection: *mut u32) -> i32;
    fn IOServiceClose(connection: u32) -> i32;
    fn IOObjectRelease(o: u32) -> i32;
    fn IOConnectCallStructMethod(
        connection: u32,
        selector: u32,
        input: *const c_void,
        input_size: usize,
        output: *mut c_void,
        output_size: *mut usize,
    ) -> i32;
}

/// `SMCParamStruct`, for the question and for the answer.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Exchange {
    key: u32,
    version: [u8; 6],
    pad: [u8; 2],
    power_limits: [u32; 4],
    size: u32,
    kind: u32,
    attributes: u8,
    pad2: [u8; 3],
    result: u8,
    status: u8,
    command: u8,
    pad3: u8,
    index: u32,
    bytes: [u8; 32],
}
const _: () = assert!(size_of::<Exchange>() == 80);

struct Smc(u32);

impl Drop for Smc {
    fn drop(&mut self) {
        // SAFETY: opened by `open`, and only closed here.
        unsafe { IOServiceClose(self.0) };
    }
}

impl Smc {
    fn open() -> Option<Self> {
        let mut connection = 0;
        // SAFETY: a constant name; the matching dictionary is consumed by the
        // call it is passed to, and the service is released after its last use.
        let rc = unsafe {
            let service = IOServiceGetMatchingService(0, IOServiceMatching(c"AppleSMC".as_ptr()));
            if service == 0 {
                return None; // a virtual Mac
            }
            #[allow(deprecated)] // libc suggests the mach2 crate; not worth a dependency
            let rc = IOServiceOpen(service, libc::mach_task_self(), 0, &mut connection);
            IOObjectRelease(service);
            rc
        };
        (rc == 0).then_some(Smc(connection))
    }

    fn ask(&self, question: Exchange) -> Option<Exchange> {
        let mut answer = Exchange::default();
        let mut size = size_of::<Exchange>();
        // SAFETY: both structs have the size that is passed along with them.
        let rc = unsafe {
            IOConnectCallStructMethod(
                self.0,
                KERNEL_INDEX,
                (&raw const question).cast(),
                size_of::<Exchange>(),
                (&raw mut answer).cast(),
                &mut size,
            )
        };
        (rc == 0 && answer.result == 0).then_some(answer)
    }

    fn info(&self, key: u32) -> Option<Exchange> {
        self.ask(Exchange {
            key,
            command: KEY_INFO,
            ..Exchange::default()
        })
    }

    fn bytes(&self, key: u32, size: u32) -> Option<[u8; 32]> {
        let answer = self.ask(Exchange {
            key,
            size,
            command: READ,
            ..Exchange::default()
        })?;
        Some(answer.bytes)
    }

    fn float(&self, key: u32) -> Option<f64> {
        let b = self.bytes(key, 4)?;
        let value = f64::from(f32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
        value.is_finite().then_some(value)
    }

    /// The names of everything there is to read as a floating point number.
    fn floats(&self) -> Vec<u32> {
        let count = u32::from_be_bytes(*b"#KEY");
        let count = self.info(count).and_then(|i| self.bytes(count, i.size));
        let count = count.map_or(0, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        (0..count)
            .filter_map(|index| {
                let at = self.ask(Exchange {
                    index,
                    command: KEY_AT,
                    ..Exchange::default()
                })?;
                // Asking what a key holds costs as much as reading it.
                b"TFP"
                    .contains(&(at.key.to_be_bytes()[0]))
                    .then_some(at.key)
            })
            .filter(|&key| self.info(key).is_some_and(|i| i.kind == FLOAT))
            .collect()
    }
}

/// The part a sensor belongs to, or `None` if there is no telling.
fn part_of(key: [u8; 4]) -> Option<(Kind, &'static str)> {
    Some(match &key {
        [b'T', b'p' | b'e', b'0'..=b'9', _] => (Kind::Cpu, "CPU"),
        [b'T', b'g', b'0'..=b'9', _] => (Kind::Gpu, "GPU"),
        // These are on the edge of the case, not on the chip.
        [b'T', b's', b'0'..=b'9', b'P'] => return None,
        [b'T', b'a' | b'f' | b'm' | b's', b'0'..=b'9', _] => (Kind::Other, "rest of the chip"),
        [b'T', b'N', b'0', _] => (Kind::Drive, "SSD"),
        [b'T', b'B', b'0'..=b'9', b'T'] => (Kind::Battery, "battery"),
        [b'T', b'W', b'0', b'P'] => (Kind::Network, "Wi-Fi"),
        _ => return None,
    })
}

struct Group {
    kind: Kind,
    name: Arc<str>,
    keys: Vec<(u32, Arc<str>)>,
}

struct FanKeys {
    name: Arc<str>,
    now: u32,
    /// Its full speed, in revolutions per minute.
    full: Option<f64>,
}

pub struct Thermometer {
    smc: Option<Smc>,
    groups: Vec<Group>,
    fans: Vec<FanKeys>,
}

impl Thermometer {
    pub fn new() -> Self {
        let smc = Smc::open();
        let keys = smc.as_ref().map(Smc::floats).unwrap_or_default();
        let mut groups: Vec<Group> = Vec::new();
        for &key in &keys {
            let text = key.to_be_bytes();
            let Some((kind, name)) = part_of(text) else {
                continue;
            };
            let sensor = (key, String::from_utf8_lossy(&text).into());
            match groups.iter_mut().find(|g| g.kind == kind) {
                Some(g) => g.keys.push(sensor),
                None => groups.push(Group {
                    kind,
                    name: name.into(),
                    keys: vec![sensor],
                }),
            }
        }
        groups.sort_by_key(|g| g.kind);
        let fan = |i: u8, what: &[u8; 2]| u32::from_be_bytes([b'F', b'0' + i, what[0], what[1]]);
        let count = (0..10).filter(|&i| keys.contains(&fan(i, b"Ac"))).count();
        let fans = (0..count as u8).map(|i| FanKeys {
            name: match (count, i) {
                (1, _) => "fan".into(),
                (2, 0) => "left fan".into(),
                (2, _) => "right fan".into(),
                _ => format!("fan {}", i + 1).into(),
            },
            now: fan(i, b"Ac"),
            full: smc.as_ref().and_then(|s| s.float(fan(i, b"Mx"))),
        });
        Thermometer {
            fans: fans.collect(),
            smc,
            groups,
        }
    }

    /// Who is looking makes no difference here: it is all quick to read.
    pub fn read(&mut self, _audience: Audience) -> Sensors {
        let Some(smc) = &self.smc else {
            return Sensors {
                missing: Some("This Mac has no sensors to read, as is usual for a virtual one."),
                ..Sensors::default()
            };
        };
        let parts = self.groups.iter().filter_map(|g| {
            let spots = g.keys.iter().filter_map(|(key, name)| {
                let celsius = smc.float(*key).filter(|c| PLAUSIBLE.contains(c))?;
                Some(Spot {
                    name: name.clone(),
                    celsius,
                    limit: None, // Apple does not say
                })
            });
            let sensors: Vec<Spot> = spots.collect();
            (!sensors.is_empty()).then(|| Part {
                kind: g.kind,
                name: g.name.clone(),
                sensors,
                watts: None,
            })
        });
        let fans = self.fans.iter().map(|f| {
            let rpm = smc.float(f.now);
            Fan {
                name: f.name.clone(),
                rpm,
                speed: rpm
                    .zip(f.full)
                    .filter(|(_, m)| *m > 0.0)
                    .map(|(r, m)| r / m),
            }
        });
        Sensors {
            parts: parts.collect(),
            fans: fans.collect(),
            watts: smc.float(u32::from_be_bytes(*b"PSTR")).filter(|w| *w > 0.0),
            missing: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensors_are_sorted_by_what_is_known_of_their_names() {
        let kind = |key: &[u8; 4]| part_of(*key).map(|(kind, _)| kind);
        assert_eq!(kind(b"Tp0C"), Some(Kind::Cpu));
        assert_eq!(kind(b"Tg1x"), Some(Kind::Gpu));
        assert_eq!(kind(b"TB1T"), Some(Kind::Battery));
        // Virtual, calibration and airflow values are not temperatures of a part.
        for key in [b"TVMX", b"TCMb", b"TaLP", b"Ts0P", b"TPDX"] {
            assert_eq!(kind(key), None);
        }
    }

    /// CI runs on a virtual Mac, which must be a normal case and not an error.
    #[test]
    fn this_mac_has_plausible_sensors_or_says_that_it_has_none() {
        let s = Thermometer::new().read(Audience::Everything);
        assert_eq!(s.parts.is_empty(), s.missing.is_some());
        for p in &s.parts {
            assert!(!p.sensors.is_empty());
            assert!(p.sensors.iter().all(|s| PLAUSIBLE.contains(&s.celsius)));
        }
        assert!(s.fans.iter().all(|f| f.rpm.is_some_and(|r| r < 20_000.0)));
    }
}
