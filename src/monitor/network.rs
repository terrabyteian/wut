//! The network interface that is shown, and how high its graphs reach.

use std::sync::Arc;

use super::past::Past;
use crate::fast::Map;
use crate::model::Link;
use crate::settings::Settings;
use crate::sys::Flow;

/// Values for the widest screen there may be.
pub const WIDE: usize = 1024;
/// No graph is fine enough to make this little look like a lot, in bytes per second.
const LEAST: f64 = 10.0 * 1024.0;
/// A graph changes its scale after as many updates that do not suit it.
const ENOUGH: u32 = 5;

/// One direction of an interface.
#[derive(Clone, Debug)]
pub struct Way {
    pub past: Past,
    pub now: f64,
    pub top: f64,
    /// Since boot, or since the totals were set to zero.
    pub total: u64,
    /// What it was then.
    zero: u64,
}

impl Way {
    fn new() -> Self {
        Way {
            past: Past::new(WIDE),
            now: 0.0,
            top: 0.0,
            total: 0,
            zero: 0,
        }
    }
    fn update(&mut self, now: Option<f64>, total: u64) {
        if let Some(now) = now {
            self.now = now;
            self.top = self.top.max(now);
            self.past.push(now);
        }
        if self.zero > total {
            self.zero = 0; // the system counts from the beginning again
        }
        self.total = total - self.zero;
    }
}

#[derive(Clone, Debug)]
pub struct Traffic {
    pub running: bool,
    pub address: Option<Arc<str>>,
    pub down: Way,
    pub up: Way,
}

/// How high a graph reaches, and for how long that has not been right.
#[derive(Clone, Copy, Default, Debug)]
struct Scale {
    full: f64,
    too_low: u32,
    too_high: u32,
}

impl Scale {
    fn judge(&mut self, now: f64) {
        if now > self.full {
            self.too_low += 1;
            self.too_high = self.too_high.saturating_sub(1);
        } else if self.full > LEAST && now < self.full / 10.0 {
            self.too_high += 1;
            self.too_low = self.too_low.saturating_sub(1);
        }
    }
    fn is_wrong(&self) -> bool {
        self.too_low >= ENOUGH || self.too_high >= ENOUGH
    }
    fn fit(&mut self, way: &Way) {
        let usual = way.past.average(ENOUGH as usize).unwrap_or(0.0);
        // More room above what has come down: it may well go up again.
        let room = if self.too_high >= ENOUGH { 3.0 } else { 1.3 };
        *self = Scale {
            full: (usual * room).max(LEAST),
            ..Scale::default()
        };
    }
}

#[derive(Default)]
pub struct Network {
    /// In the order that the system lists them.
    names: Vec<Arc<str>>,
    traffic: Map<Arc<str>, Traffic>,
    pub chosen: Option<Arc<str>>,
    down: Scale,
    up: Scale,
}

impl Network {
    pub fn update(&mut self, links: &[Link], s: &Settings) {
        self.names.clear();
        self.names.extend(links.iter().map(|l| l.name.clone()));
        let names = &self.names;
        self.traffic.retain(|name, _| names.contains(name));
        for l in links {
            let t = self
                .traffic
                .entry(l.name.clone())
                .or_insert_with(|| Traffic {
                    running: false,
                    address: None,
                    down: Way::new(),
                    up: Way::new(),
                });
            (t.running, t.address) = (l.running, l.address.clone());
            let Flow { read, written } = l.total;
            t.down.update(l.rate.map(|r| r.0), read);
            t.up.update(l.rate.map(|r| r.1), written);
        }
        if !self.chosen.as_ref().is_some_and(|c| names.contains(c)) {
            self.chosen = self.usual(&s.interface);
            self.rescale(s);
            return;
        }
        let Some(t) = self.chosen.as_ref().and_then(|c| self.traffic.get(c)) else {
            return;
        };
        let (down, up) = (t.down.now, t.up.now);
        // If both have the same scale, the one that carries more decides.
        if !s.scale_shared || down >= up {
            self.down.judge(down);
        }
        if !s.scale_shared || up >= down {
            self.up.judge(up);
        }
        match (self.down.is_wrong(), self.up.is_wrong()) {
            (false, false) => {}
            (d, _) if s.scale_shared => {
                let (one, way) = if d {
                    (&mut self.down, &t.down)
                } else {
                    (&mut self.up, &t.up)
                };
                one.fit(way);
                (self.down, self.up) = (*one, *one);
            }
            (d, u) => {
                if d {
                    self.down.fit(&t.down);
                }
                if u {
                    self.up.fit(&t.up);
                }
            }
        }
    }

    /// The one from the settings, or the one that has carried the most and is connected.
    fn usual(&self, wanted: &str) -> Option<Arc<str>> {
        let by_use = |name: &&Arc<str>| {
            let t = &self.traffic[*name];
            (t.running, t.down.total.saturating_add(t.up.total))
        };
        let named = self.names.iter().find(|n| ***n == *wanted);
        named
            .or(self.names.iter().rev().max_by_key(by_use))
            .cloned()
    }

    pub fn rescale(&mut self, s: &Settings) {
        let Some(t) = self.chosen.as_ref().and_then(|c| self.traffic.get(c)) else {
            return;
        };
        self.down.fit(&t.down);
        self.up.fit(&t.up);
        if s.scale_shared {
            let one = if t.down.now >= t.up.now {
                self.down
            } else {
                self.up
            };
            (self.down, self.up) = (one, one);
        }
    }

    pub fn shown(&self) -> Option<(&Arc<str>, &Traffic)> {
        let name = self.chosen.as_ref()?;
        Some((name, self.traffic.get(name)?))
    }

    /// How high the graphs reach, down and up, in bytes per second.
    pub fn scales(&self, s: &Settings) -> (f64, f64) {
        if s.scale_adapts {
            (self.down.full.max(LEAST), self.up.full.max(LEAST))
        } else {
            (s.download_scale.max(1.0), s.upload_scale.max(1.0))
        }
    }

    pub fn step(&mut self, back: bool, s: &Settings) {
        let n = self.names.len();
        let at = self.chosen.as_ref();
        let at = at.and_then(|c| self.names.iter().position(|n| n == c));
        if let Some(at) = at {
            let to = if back { at + n - 1 } else { at + 1 } % n;
            self.chosen = Some(self.names[to].clone());
            self.rescale(s);
        }
    }

    pub fn is_zeroed(&self) -> bool {
        self.shown()
            .is_some_and(|(_, t)| t.down.zero + t.up.zero > 0)
    }

    /// Counts what goes through from now on, or since boot again.
    pub fn toggle_zero(&mut self) {
        let zeroed = self.is_zeroed();
        let Some(t) = self.chosen.as_ref().and_then(|c| self.traffic.get_mut(c)) else {
            return;
        };
        for way in [&mut t.down, &mut t.up] {
            let since_boot = way.total + way.zero;
            way.zero = if zeroed { 0 } else { since_boot };
            way.total = since_boot - way.zero;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(name: &str, running: bool, total: (u64, u64), rate: (f64, f64)) -> Link {
        Link {
            name: name.into(),
            running,
            address: None,
            total: Flow {
                read: total.0,
                written: total.1,
            },
            rate: Some(rate),
        }
    }

    fn name(n: &Network) -> &str {
        n.chosen.as_deref().unwrap_or("-")
    }

    #[test]
    fn it_begins_with_the_one_that_is_used() {
        let links = [
            link("lo", true, (5, 5), (0.0, 0.0)),
            link("eth0", false, (900, 900), (0.0, 0.0)),
            link("wlan0", true, (100, 100), (0.0, 0.0)),
        ];
        let s = Settings::parse("");
        let mut n = Network::default();
        n.update(&links, &s);
        assert_eq!(name(&n), "wlan0");
        let steps = [false, false, true].map(|back| {
            n.step(back, &s);
            name(&n).to_string()
        });
        assert_eq!(steps, ["lo", "eth0", "lo"]);
        // It is unplugged.
        n.update(&links[1..], &s);
        assert_eq!(name(&n), "wlan0");

        let mut n = Network::default();
        n.update(&links, &Settings::parse("net_iface = \"eth0\""));
        assert_eq!(name(&n), "eth0");
        n.update(&[], &s);
        assert_eq!(name(&n), "-");
        n.step(true, &s);
        n.toggle_zero();
    }

    #[test]
    fn a_graph_grows_and_shrinks_when_it_has_been_wrong_for_a_while() {
        for shared in [false, true] {
            let s = Settings::parse(&format!("net_sync = {shared}"));
            let mut n = Network::default();
            let mut take = |rate: (f64, f64), times| {
                for _ in 0..times {
                    n.update(&[link("a", true, (0, 0), rate)], &s);
                }
                n.scales(&s)
            };
            assert_eq!(take((0.0, 0.0), 1), (LEAST, LEAST));
            assert_eq!(take((1e6, 1e5), 4), (LEAST, LEAST), "may be over soon");
            let up = if shared { 1.3e6 } else { 1.3e5 };
            let scales = take((1e6, 1e5), 5);
            assert!((scales.0 - 1.3e6).abs() < 1.0, "{scales:?}");
            assert!((scales.1 - up).abs() < 1.0, "{scales:?}");
            let scales = take((1e4, 1e3), 20);
            assert!((scales.0 - 3e4).abs() < 1.0, "{scales:?}");
        }
        let fixed = Settings::parse("net_auto = false\nnet_download = 8\nnet_upload = 16");
        let mib = 1024.0 * 1024.0;
        assert_eq!(Network::default().scales(&fixed), (mib, 2.0 * mib));
    }

    #[test]
    fn totals_can_begin_at_zero_and_go_back() {
        let s = Settings::parse("");
        let mut n = Network::default();
        let totals = |n: &mut Network, down, up| {
            n.update(&[link("a", true, (down, up), (0.0, 0.0))], &s);
            let t = n.shown().unwrap().1;
            (t.down.total, t.up.total)
        };
        assert_eq!(totals(&mut n, 100, 10), (100, 10));
        n.toggle_zero();
        assert!(n.is_zeroed());
        assert_eq!(totals(&mut n, 150, 12), (50, 2));
        n.toggle_zero();
        assert_eq!(totals(&mut n, 160, 13), (160, 13));
        n.toggle_zero();
        // The counters of the system have started over.
        assert_eq!(totals(&mut n, 7, 3), (7, 3));
    }
}
