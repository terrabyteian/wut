//! Temperatures, fans and power on Linux: what drivers publish in
//! /sys/class/hwmon, and thermal zones where there is no such driver.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::nvml::Nvml;
use super::{Audience, Fan, Kind, Part, Sensors, Spot};
use crate::identity::clean;

/// An input that is not connected reads as something no part survives, or as
/// far below freezing.
const PLAUSIBLE: std::ops::Range<f64> = 1.0..150.0;
/// Some firmware reports nonsense for a limit, 65261.8° for example.
const LIMITS: std::ops::Range<f64> = 30.0..150.0;

struct Sensor {
    name: Arc<str>,
    file: PathBuf,
    limit: Option<f64>,
}

struct Chip {
    kind: Kind,
    name: Arc<str>,
    sensors: Vec<Sensor>,
    /// In microwatts.
    power: Option<PathBuf>,
    /// A graphics card's own, in bytes.
    memory: u64,
    /// A disk that asking keeps from spinning down.
    disturbed: bool,
}

struct FanFiles {
    name: Arc<str>,
    now: PathBuf,
    full: Option<f64>,
}

/// A counter of the energy the processor has used, in microjoules.
struct Energy {
    file: PathBuf,
    wraps_at: u64,
    last: Option<(Instant, u64)>,
}

pub struct Thermometer {
    chips: Vec<Chip>,
    fans: Vec<FanFiles>,
    energy: Option<Energy>,
    nvidia: Option<Nvml>,
}

fn text(path: &Path) -> Option<String> {
    let text = clean(fs::read_to_string(path).ok()?.trim());
    (!text.is_empty()).then_some(text)
}

fn number(path: &Path) -> Option<f64> {
    text(path)?.parse().ok()
}

/// Files give thousandths of a degree.
fn degrees(path: &Path) -> Option<f64> {
    Some(number(path)? / 1000.0)
}

fn entries(dir: &Path) -> Vec<PathBuf> {
    let all = fs::read_dir(dir).into_iter().flatten().flatten();
    let mut all: Vec<PathBuf> = all.map(|e| e.path()).collect();
    // hwmon10 comes after hwmon9.
    all.sort_by_key(|p| (p.as_os_str().len(), p.clone()));
    all
}

/// The numbers `n` for which there is a file `<what><n>_input`.
fn inputs(dir: &Path, what: &str) -> Vec<u32> {
    let mut found: Vec<u32> = entries(dir)
        .iter()
        .filter_map(|p| {
            let name = p.file_name()?.to_str()?;
            name.strip_prefix(what)?
                .strip_suffix("_input")?
                .parse()
                .ok()
        })
        .collect();
    found.sort_unstable();
    found
}

/// What a driver's sensors are on, by the name it goes by.
fn kind_of(driver: &str) -> Kind {
    let is = |names: &[&str]| names.iter().any(|n| driver.starts_with(n));
    match () {
        _ if is(&[
            "coretemp", "k10temp", "k8temp", "zenpower", "cpu", "x86_pkg", "soc",
        ]) =>
        {
            Kind::Cpu
        }
        _ if is(&["amdgpu", "radeon", "nouveau", "i915", "xe", "gpu"]) => Kind::Gpu,
        _ if is(&["nvme", "drivetemp"]) => Kind::Drive,
        _ if is(&["spd5118", "jc42"]) => Kind::Memory,
        _ if is(&[
            "iwlwifi", "ath1", "mt7", "rtw", "r8169", "igc", "enp", "eth",
        ]) =>
        {
            Kind::Network
        }
        _ if is(&["BAT"]) => Kind::Battery,
        _ if is(&[
            "acpitz", "nct", "it8", "f71", "w83", "asus", "gigabyte", "dell", "thinkpad",
        ]) =>
        {
            Kind::Board
        }
        _ => Kind::Other,
    }
}

fn title(kind: Kind, driver: &str, device: &Path) -> String {
    match kind {
        Kind::Cpu => "CPU".into(),
        Kind::Gpu => "GPU".into(),
        Kind::Drive => text(&device.join("model")).unwrap_or_else(|| "drive".into()),
        Kind::Memory => "memory module".into(),
        Kind::Network => "network card".into(),
        Kind::Board => "mainboard".into(),
        Kind::Battery => "battery".into(),
        Kind::Other => driver.into(),
    }
}

/// Gives the second "x" the name "x 2".
fn unique(name: String, taken: impl Fn(&str) -> bool) -> Arc<str> {
    if !taken(&name) {
        return name.into();
    }
    let numbered = (2..).map(|n| format!("{name} {n}"));
    let free = numbered.into_iter().find(|n| !taken(n));
    free.unwrap_or(name).into()
}

impl Thermometer {
    pub fn new() -> Self {
        Thermometer {
            nvidia: Nvml::open(),
            ..Thermometer::at(Path::new("/sys"))
        }
    }

    fn at(sys: &Path) -> Self {
        let (mut chips, mut fans): (Vec<Chip>, Vec<FanFiles>) = (Vec::new(), Vec::new());
        for dir in entries(&sys.join("class/hwmon")) {
            let Some(driver) = text(&dir.join("name")) else {
                continue;
            };
            let kind = kind_of(&driver);
            let mut sensors: Vec<Sensor> = Vec::new();
            for n in inputs(&dir, "temp") {
                let file = |what: &str| dir.join(format!("temp{n}_{what}"));
                // Tctl is what AMD's cooling goes by; on some models it is set
                // higher than the temperature, which is then Tdie.
                let label = text(&file("label")).unwrap_or_else(|| format!("sensor {n}"));
                sensors.push(Sensor {
                    name: unique(label, |n| sensors.iter().any(|s| *s.name == *n)),
                    file: file("input"),
                    limit: degrees(&file("crit")).filter(|c| LIMITS.contains(c)),
                });
            }
            if sensors.iter().any(|s| &*s.name == "Tdie") {
                sensors.retain(|s| &*s.name != "Tctl");
            }
            if !sensors.is_empty() {
                let name = title(kind, &driver, &dir.join("device"));
                let power = ["power1_average", "power1_input"].map(|f| dir.join(f));
                chips.push(Chip {
                    disturbed: driver == "drivetemp",
                    kind,
                    name: unique(name, |n| chips.iter().any(|c| *c.name == *n)),
                    sensors,
                    power: power.into_iter().find(|f| number(f).is_some()),
                    memory: number(&dir.join("device/mem_info_vram_total")).unwrap_or(0.0) as u64,
                });
            }
            for n in inputs(&dir, "fan") {
                let file = |what: &str| dir.join(format!("fan{n}_{what}"));
                let label = text(&file("label")).unwrap_or_else(|| match kind {
                    Kind::Gpu => "GPU fan".into(),
                    _ => format!("fan {n}"),
                });
                fans.push(FanFiles {
                    name: unique(label, |n| fans.iter().any(|f| *f.name == *n)),
                    now: file("input"),
                    full: number(&file("max")).filter(|m| *m > 0.0),
                });
            }
        }
        if !chips.iter().any(|c| c.kind == Kind::Cpu) {
            chips.extend(zones(&sys.join("class/thermal")));
        }
        // The largest graphics card first, as in `linux.rs`.
        chips.sort_by_key(|c| (c.kind, std::cmp::Reverse(c.memory)));
        let rapl = sys.join("class/powercap/intel-rapl:0"); // AMD's as well
        Thermometer {
            chips,
            fans,
            energy: number(&rapl.join("energy_uj")).map(|_| Energy {
                file: rapl.join("energy_uj"),
                wraps_at: number(&rapl.join("max_energy_range_uj")).unwrap_or(0.0) as u64,
                last: None,
            }),
            nvidia: None,
        }
    }

    pub fn read(&mut self, audience: Audience) -> Sensors {
        let main = audience == Audience::Main;
        let wanted = |c: &&Chip| match audience {
            Audience::Nobody => !c.disturbed,
            Audience::Main => matches!(c.kind, Kind::Cpu | Kind::Gpu),
            Audience::Everything => true,
        };
        let processor = self.energy.as_mut().and_then(Energy::watts);
        let parts: Vec<Part> = self
            .chips
            .iter()
            .filter(wanted)
            .filter_map(|c| {
                let spots = c.sensors.iter().filter_map(|s| {
                    let celsius = degrees(&s.file).filter(|c| PLAUSIBLE.contains(c))?;
                    Some(Spot {
                        name: s.name.clone(),
                        celsius,
                        limit: s.limit,
                    })
                });
                let sensors: Vec<Spot> = spots.collect();
                let own = || Some(number(c.power.as_ref()?)? / 1e6);
                (!sensors.is_empty()).then(|| Part {
                    kind: c.kind,
                    name: c.name.clone(),
                    sensors,
                    watts: own().or(processor.filter(|_| &*c.name == "CPU")),
                })
            })
            .collect();
        let nvidia = self.nvidia.iter();
        let mut parts: Vec<Part> = nvidia.flat_map(Nvml::parts).chain(parts).collect();
        parts.sort_by_key(|p| p.kind);
        // An empty header reads 0 for ever, like a fan that stands still. Only one
        // that says what it is for is worth a line then.
        // An NVIDIA card takes longer to say how fast its fan turns than all the rest.
        let fans = self.fans.iter().filter(|_| !main).filter_map(|f| {
            let rpm = number(&f.now)?;
            let numbered = f.name.strip_prefix("fan ").is_some();
            (rpm > 0.0 || !numbered).then(|| Fan {
                name: f.name.clone(),
                rpm: Some(rpm),
                speed: f.full.map(|full| rpm / full),
            })
        });
        Sensors {
            fans: self
                .nvidia
                .iter()
                .filter(|_| !main)
                .flat_map(Nvml::fans)
                .chain(fans)
                .collect(),
            missing: (parts.is_empty() && !main).then_some(
                "Linux reports no temperature sensors here, as is usual in a virtual machine or container.",
            ),
            parts,
            watts: None,
        }
    }
}

impl Energy {
    /// Since the last reading. Only root may look, because of what the power a
    /// processor draws gives away.
    fn watts(&mut self) -> Option<f64> {
        let now = (Instant::now(), number(&self.file)? as u64);
        let (then, before) = self.last.replace(now)?;
        let used = match now.1.checked_sub(before) {
            Some(used) => used,
            None => (now.1 + self.wraps_at).checked_sub(before)?,
        };
        let seconds = (now.0 - then).as_secs_f64();
        (seconds > 0.0).then_some(used as f64 / 1e6 / seconds)
    }
}

/// Boards without a driver of the other kind, most of them ARM.
fn zones(dir: &Path) -> Option<Chip> {
    let mut sensors: Vec<Sensor> = Vec::new();
    for zone in entries(dir) {
        let Some(name) = text(&zone.join("type")).filter(|t| kind_of(t) == Kind::Cpu) else {
            continue;
        };
        if degrees(&zone.join("temp")).is_some() {
            sensors.push(Sensor {
                name: unique(name, |n| sensors.iter().any(|s| *s.name == *n)),
                file: zone.join("temp"),
                limit: None,
            });
        }
    }
    (!sensors.is_empty()).then(|| Chip {
        kind: Kind::Cpu,
        name: "CPU".into(),
        sensors,
        power: None,
        memory: 0,
        disturbed: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up /sys, gone when dropped.
    struct Sys(PathBuf);

    impl Sys {
        fn new(name: &str, files: &[(&str, &str)]) -> Self {
            let root = std::env::temp_dir().join(format!("wut-{name}-{}", std::process::id()));
            for (path, content) in files {
                let path = root.join("class").join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
            Sys(root)
        }
    }

    impl Drop for Sys {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_desktop_reads_as_its_parts() {
        let sys = Sys::new(
            "desktop",
            &[
                ("hwmon/hwmon0/name", "nvme\n"),
                ("hwmon/hwmon0/device/model", "Samsung SSD 990 PRO 2TB   \n"),
                ("hwmon/hwmon0/temp1_input", "41850\n"),
                ("hwmon/hwmon0/temp1_label", "Composite\n"),
                ("hwmon/hwmon0/temp1_crit", "84850\n"),
                ("hwmon/hwmon0/temp2_input", "55850\n"),
                ("hwmon/hwmon0/temp2_crit", "65261850\n"),
                ("hwmon/hwmon1/name", "k10temp\n"),
                ("hwmon/hwmon1/temp1_input", "81000\n"),
                ("hwmon/hwmon1/temp1_label", "Tctl\n"),
                ("hwmon/hwmon1/temp2_input", "71000\n"),
                ("hwmon/hwmon1/temp2_label", "Tdie\n"),
                ("hwmon/hwmon2/name", "amdgpu\n"),
                ("hwmon/hwmon2/temp1_input", "50000\n"),
                ("hwmon/hwmon2/power1_average", "203000000\n"),
                ("hwmon/hwmon2/fan1_input", "0\n"),
                ("hwmon/hwmon2/fan1_max", "3300\n"),
                ("hwmon/hwmon3/name", "nct6799\n"),
                ("hwmon/hwmon3/temp1_input", "-62000\n"),
                ("hwmon/hwmon3/temp2_input", "35000\n"),
                ("hwmon/hwmon3/fan1_input", "0\n"),
                ("hwmon/hwmon3/fan2_input", "812\n"),
            ],
        );
        let s = Thermometer::at(&sys.0).read(Audience::Everything);
        let names: Vec<_> = s.parts.iter().map(|p| &*p.name).collect();
        assert_eq!(
            names,
            ["CPU", "GPU", "Samsung SSD 990 PRO 2TB", "mainboard"]
        );
        let [cpu, gpu, drive, board] = &s.parts[..] else {
            panic!()
        };
        assert_eq!((cpu.sensors.len(), cpu.sensors[0].celsius), (1, 71.0));
        assert_eq!(gpu.watts, Some(203.0));
        assert_eq!(drive.sensors.len(), 2);
        let speaker = drive.speaker().unwrap();
        assert_eq!((speaker.celsius, speaker.limit), (41.85, Some(84.85)));
        assert_eq!(board.sensors.len(), 1, "one input is not connected");
        // The graphics card's fan stands still; the first header is empty.
        let fans: Vec<_> = s.fans.iter().map(|f| (&*f.name, f.rpm, f.speed)).collect();
        assert_eq!(
            fans,
            [
                ("GPU fan", Some(0.0), Some(0.0)),
                ("fan 2", Some(812.0), None)
            ]
        );
        assert_eq!(s.missing, None);
    }

    #[test]
    fn a_disk_is_not_kept_awake_for_nobody() {
        let sys = Sys::new(
            "disk",
            &[
                ("hwmon/hwmon0/name", "drivetemp\n"),
                ("hwmon/hwmon0/temp1_input", "31000\n"),
                ("hwmon/hwmon1/name", "coretemp\n"),
                ("hwmon/hwmon1/temp1_input", "50000\n"),
            ],
        );
        let mut t = Thermometer::at(&sys.0);
        let mut parts = |audience| t.read(audience).parts.len();
        assert_eq!(parts(Audience::Nobody), 1);
        assert_eq!(parts(Audience::Main), 1);
        assert_eq!(parts(Audience::Everything), 2);
    }

    #[test]
    fn a_board_without_drivers_has_its_thermal_zones() {
        let sys = Sys::new(
            "board",
            &[
                ("thermal/thermal_zone0/type", "cpu-thermal\n"),
                ("thermal/thermal_zone0/temp", "48312\n"),
                ("thermal/thermal_zone1/type", "ddr\n"),
                ("thermal/thermal_zone1/temp", "40000\n"),
            ],
        );
        let s = Thermometer::at(&sys.0).read(Audience::Everything);
        assert_eq!((s.parts.len(), s.parts[0].sensors.len()), (1, 1));
        assert_eq!(s.parts[0].sensors[0].celsius, 48.312);
    }

    #[test]
    fn no_sensors_is_said_and_not_an_error() {
        let s = Thermometer::at(Path::new("/nonexistent")).read(Audience::Everything);
        assert!(s.parts.is_empty() && s.missing.is_some());
        Thermometer::new().read(Audience::Everything); // and this machine is no problem either
    }
}
