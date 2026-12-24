//! What the sensors have said so far: now, lowest, highest, and the way there.
//! No I/O.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::fast::Map;
use crate::model::{Group, Remark, Tone};
use crate::sys::{Fan, Kind, Sensors};

/// Temperatures move slowly, and reading them is not free.
pub const EVERY: Duration = Duration::from_secs(2);
/// While nobody is looking at them, beyond the two in the usage pane.
pub const UNSEEN_EVERY: Duration = Duration::from_secs(8);
/// In steps of `EVERY`: four minutes.
const HISTORY: usize = 120;
/// This close to its limit a part is about to slow down, or does already.
const AT_LIMIT: f64 = 3.0;
const NEAR_LIMIT: f64 = 10.0;

/// One temperature over time, in °C.
#[derive(Clone, Default, Debug)]
pub struct Trace {
    pub now: f64,
    pub low: f64,
    pub high: f64,
    /// One value per `EVERY`, oldest first. The last reading holds until the next.
    pub past: VecDeque<f64>,
}

impl Trace {
    fn push(&mut self, celsius: f64, steps: usize) {
        if self.past.is_empty() {
            (self.now, self.low, self.high) = (celsius, celsius, celsius);
        }
        for _ in 1..steps {
            remember(&mut self.past, self.now);
        }
        self.now = celsius;
        self.low = self.low.min(celsius);
        self.high = self.high.max(celsius);
        remember(&mut self.past, celsius);
    }
}

fn remember(past: &mut VecDeque<f64>, value: f64) {
    past.push_back(value);
    if past.len() > HISTORY {
        past.pop_front();
    }
}

#[derive(Clone, Debug)]
pub struct Part {
    pub kind: Kind,
    pub name: Arc<str>,
    /// Of the sensor that speaks for it, whichever that was at the time.
    pub heat: Trace,
    /// Of that same sensor.
    pub limit: Option<f64>,
    pub watts: Option<f64>,
    /// In the order the system lists them: sorted by heat they would never sit still.
    pub sensors: Vec<(Arc<str>, Trace)>,
}

impl Part {
    /// How far it is on the way to its limit, or to what is usual for its kind
    /// if it does not name one. For colors only, never as a figure.
    pub fn strain(&self, celsius: f64) -> f64 {
        let usual = match self.kind {
            Kind::Cpu | Kind::Gpu | Kind::Other => 105.0,
            Kind::Board | Kind::Network => 95.0,
            Kind::Drive | Kind::Memory => 85.0,
            Kind::Battery => 50.0,
        };
        // Room temperature is no strain at all.
        ((celsius - 25.0) / (self.limit.unwrap_or(usual) - 25.0).max(1.0)).clamp(0.0, 1.0)
    }
}

/// Everything the temperature pane shows. Made once per reading and shared.
#[derive(Clone, Default, Debug)]
pub struct Heat {
    /// Whether the sensors have been read at all yet.
    pub known: bool,
    pub parts: Vec<Part>,
    pub fans: Vec<Fan>,
    pub watts: Option<f64>,
    pub watts_past: VecDeque<f64>,
    pub missing: Option<&'static str>,
}

impl Heat {
    fn first(&self, kind: Kind) -> Option<&Part> {
        self.parts.iter().find(|p| p.kind == kind)
    }
    pub fn cpu(&self) -> Option<&Part> {
        self.first(Kind::Cpu)
    }
    pub fn gpu(&self) -> Option<&Part> {
        self.first(Kind::Gpu)
    }

    /// Parts at or near the limit they name themselves, worst first. Without a
    /// limit there is nothing to be near to.
    pub fn trouble(&self, groups: &[Group]) -> Vec<Remark> {
        let mut found: Vec<(f64, Remark)> = Vec::new();
        for p in &self.parts {
            let Some(limit) = p.limit else { continue };
            let room = limit - p.heat.now;
            let tone = match room {
                r if r <= AT_LIMIT => Tone::Alarm,
                r if r <= NEAR_LIMIT => Tone::Notice,
                _ => continue,
            };
            let near = if tone == Tone::Alarm { "at" } else { "near" };
            let busiest = groups
                .iter()
                .filter(|g| p.kind == Kind::Cpu && g.cpu.unwrap_or(0.0) >= 1.0)
                .max_by(|a, b| a.cpu.unwrap_or(0.0).total_cmp(&b.cpu.unwrap_or(0.0)));
            let why = busiest.map_or(String::new(), |g| format!(", busy with {}", g.name));
            let text = format!("{} {near} its limit, {}{why}", p.name, degrees(p.heat.now));
            found.push((room, Remark { tone, text }));
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        found.into_iter().map(|(_, r)| r).collect()
    }

    /// The headline of the temperature pane.
    pub fn verdict(&self, groups: &[Group]) -> Vec<Remark> {
        let calm = |text| Remark {
            tone: Tone::Calm,
            text,
        };
        let mut out = self.trouble(groups);
        let hottest = self
            .parts
            .iter()
            .map(|p| (p, p.heat.now))
            // What is nameless only counts if there is nothing else.
            .filter(|(p, _)| {
                p.kind != Kind::Other || self.parts.iter().all(|p| p.kind == Kind::Other)
            })
            .max_by(|a, b| a.0.strain(a.1).total_cmp(&b.0.strain(b.1)));
        match hottest {
            Some((p, now)) if out.is_empty() => {
                let limited = self.parts.iter().any(|p| p.limit.is_some());
                let state = match p.strain(now) {
                    s if s < 0.5 => "Cool",
                    s if s < 0.85 => "Warm",
                    _ => "Hot",
                };
                let but = if limited && state != "Hot" {
                    ", nothing near its limit"
                } else {
                    ""
                };
                out.push(calm(format!("{state}{but}")));
                out.push(calm(format!("hottest is {}, {}", p.name, degrees(now))));
            }
            _ => {}
        }
        let turning: Vec<&Fan> = self
            .fans
            .iter()
            .filter(|f| f.rpm.or(f.speed) > Some(0.0))
            .collect();
        if !self.fans.is_empty() && self.fans.iter().all(|f| f.rpm.or(f.speed).is_some()) {
            out.push(calm(match (turning.len(), self.fans.len()) {
                (0, 1) => "fan off".into(),
                (0, _) => "fans off".into(),
                (n, all) if n == all => {
                    match self.fans.iter().filter_map(|f| f.speed).reduce(f64::max) {
                        Some(s) => format!("fans up to {:.0}%", s * 100.0),
                        None if all == 1 => "fan on".into(),
                        None => "fans on".into(),
                    }
                }
                (n, all) => format!("{n} of {all} fans on"),
            }));
        }
        out
    }
}

pub fn degrees(celsius: f64) -> String {
    format!("{celsius:.0}°")
}

type Key = (Arc<str>, Option<Arc<str>>);

/// Turns readings into a `Heat`. A sensor that falls silent keeps its past, as
/// those of a part that is switched off now and then do.
#[derive(Default)]
pub struct Memory {
    traces: Map<Key, (Trace, Instant)>,
    watts: Option<(f64, Instant)>,
    watts_past: VecDeque<f64>,
}

/// How many steps of the history lie between two readings.
fn steps(from: Instant, to: Instant) -> usize {
    let n = to.saturating_duration_since(from).as_secs_f64() / EVERY.as_secs_f64();
    (n.round() as usize).clamp(1, HISTORY)
}

impl Memory {
    /// Lowest and highest start again from here.
    pub fn forget(&mut self, heat: &Heat) -> Heat {
        for (t, _) in self.traces.values_mut() {
            (t.low, t.high) = (t.now, t.now);
        }
        let mut heat = heat.clone();
        let all = heat.parts.iter_mut().flat_map(|p| {
            let own = p.sensors.iter_mut().map(|(_, t)| t);
            std::iter::once(&mut p.heat).chain(own)
        });
        for t in all {
            (t.low, t.high) = (t.now, t.now);
        }
        heat
    }

    fn trace(&mut self, part: &Arc<str>, sensor: Option<&Arc<str>>, c: f64, at: Instant) -> Trace {
        let key = (part.clone(), sensor.cloned());
        let (trace, last) = self.traces.entry(key).or_insert((Trace::default(), at));
        trace.push(c, steps(*last, at));
        *last = at;
        trace.clone()
    }

    pub fn take(&mut self, s: Sensors, at: Instant) -> Heat {
        let parts = s.parts.into_iter().filter_map(|p| {
            let speaker = p.speaker()?;
            let (celsius, limit) = (speaker.celsius, speaker.limit);
            let own = p.sensors.iter();
            let sensors: Vec<(Arc<str>, Trace)> = own
                .map(|r| {
                    (
                        r.name.clone(),
                        self.trace(&p.name, Some(&r.name), r.celsius, at),
                    )
                })
                .collect();
            Some(Part {
                kind: p.kind,
                heat: self.trace(&p.name, None, celsius, at),
                name: p.name,
                limit,
                watts: p.watts,
                sensors,
            })
        });
        let parts = parts.collect();
        if let Some(w) = s.watts {
            if let Some((before, then)) = self.watts {
                for _ in 1..steps(then, at) {
                    remember(&mut self.watts_past, before);
                }
            }
            remember(&mut self.watts_past, w);
            self.watts = Some((w, at));
        }
        Heat {
            known: true,
            parts,
            fans: s.fans,
            watts: s.watts,
            watts_past: self.watts_past.clone(),
            missing: s.missing,
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::sys::{self, Spot};

    pub fn part(kind: Kind, name: &str, limit: Option<f64>, sensors: &[(&str, f64)]) -> sys::Part {
        let spot = |(name, celsius): &(&str, f64)| Spot {
            name: (*name).into(),
            celsius: *celsius,
            limit,
        };
        sys::Part {
            kind,
            name: name.into(),
            sensors: sensors.iter().map(spot).collect(),
            watts: None,
        }
    }

    fn reading(cpu: &[(&str, f64)]) -> Sensors {
        Sensors {
            parts: vec![part(Kind::Cpu, "CPU", Some(95.0), cpu)],
            ..Sensors::default()
        }
    }

    fn texts(remarks: Vec<Remark>) -> Vec<String> {
        remarks.into_iter().map(|r| r.text).collect()
    }

    #[test]
    fn the_hottest_sensor_speaks_for_its_part_whichever_it_is() {
        let mut m = Memory::default();
        m.take(reading(&[("a", 50.0), ("b", 40.0)]), Instant::now());
        let h = m.take(reading(&[("a", 45.0), ("b", 60.0)]), Instant::now());
        let cpu = h.cpu().unwrap();
        let heat = &cpu.heat;
        assert_eq!((heat.now, heat.low, heat.high), (60.0, 50.0, 60.0));
        assert_eq!(heat.past, [50.0, 60.0]);
        assert_eq!((&*cpu.sensors[1].0, cpu.sensors[1].1.low), ("b", 40.0));
    }

    /// An AMD card's hot spot may get hotter than its edge.
    #[test]
    fn each_sensor_is_held_against_its_own_limit() {
        let mut card = part(
            Kind::Gpu,
            "GPU",
            None,
            &[("edge", 70.0), ("junction", 98.0)],
        );
        card.sensors[0].limit = Some(100.0);
        card.sensors[1].limit = Some(110.0);
        let heat = |card: &sys::Part| {
            let s = Sensors {
                parts: vec![card.clone()],
                ..Sensors::default()
            };
            Memory::default().take(s, Instant::now())
        };
        let h = heat(&card);
        let gpu = h.gpu().unwrap();
        assert_eq!((gpu.heat.now, gpu.limit), (98.0, Some(110.0)));
        assert_eq!(texts(h.trouble(&[])), [""; 0]);
        // A disk's extra sensors have no limit, and are often the hotter ones.
        card.sensors[1].limit = None;
        let h = heat(&card);
        let gpu = h.gpu().unwrap();
        assert_eq!((gpu.heat.now, gpu.limit), (70.0, Some(100.0)));
    }

    #[test]
    fn a_silent_sensor_is_left_out_but_not_forgotten() {
        let mut m = Memory::default();
        m.take(reading(&[("a", 50.0), ("b", 90.0)]), Instant::now());
        let h = m.take(reading(&[("a", 45.0)]), Instant::now());
        assert_eq!(h.cpu().unwrap().sensors.len(), 1);
        let h = m.take(reading(&[("a", 45.0), ("b", 30.0)]), Instant::now());
        let b = &h.cpu().unwrap().sensors[1].1;
        assert_eq!((b.low, b.high), (30.0, 90.0));
        let h = m.forget(&h);
        let heat = h.cpu().unwrap().heat.clone();
        assert_eq!((heat.low, heat.high), (45.0, 45.0));
        let h = m.take(reading(&[("a", 47.0)]), Instant::now());
        assert_eq!(h.cpu().unwrap().heat.low, 45.0);
    }

    #[test]
    fn history_keeps_time_when_readings_are_far_apart() {
        let (mut m, t) = (Memory::default(), Instant::now());
        m.take(reading(&[("a", 40.0)]), t);
        m.take(reading(&[("a", 50.0)]), t + EVERY);
        let h = m.take(reading(&[("a", 70.0)]), t + EVERY + UNSEEN_EVERY);
        let past = &h.cpu().unwrap().heat.past;
        assert_eq!(*past, [40.0, 50.0, 50.0, 50.0, 50.0, 70.0]);
        let h = m.take(reading(&[("a", 60.0)]), t + Duration::from_secs(90_000));
        assert_eq!(h.cpu().unwrap().heat.past.len(), HISTORY);
    }

    #[test]
    fn only_a_part_that_names_a_limit_can_be_near_it() {
        let mut m = Memory::default();
        let at = |m: &mut Memory, c| m.take(reading(&[("a", c)]), Instant::now());
        assert_eq!(texts(at(&mut m, 60.0).trouble(&[])), [""; 0]);
        assert_eq!(
            texts(at(&mut m, 55.0).verdict(&[]))[0],
            "Cool, nothing near its limit"
        );
        let near = at(&mut m, 87.0).trouble(&[]);
        assert_eq!(
            (near[0].tone, &*near[0].text),
            (Tone::Notice, "CPU near its limit, 87°")
        );
        assert_eq!(at(&mut m, 94.0).trouble(&[])[0].tone, Tone::Alarm);
        let mut unlimited = reading(&[("a", 100.0)]);
        unlimited.parts[0].sensors[0].limit = None;
        let h = m.take(unlimited, Instant::now());
        assert!(h.trouble(&[]).is_empty());
        assert_eq!(texts(h.verdict(&[])), ["Hot", "hottest is CPU, 100°"]);
    }
}
