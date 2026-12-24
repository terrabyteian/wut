//! Turns counters into rates, and processes into answers.
//!
//! Every rate is "what happened over the last second", whatever the refresh
//! rate: refreshing faster slides that window more smoothly instead of
//! dividing ever smaller, noisier differences.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::fast::{Clock, Map, Nanos, Set, MS, SEC};
use crate::heat::{self, Heat};
use crate::identity::Identity;
use crate::sys::{Flow, Gpu, Memory, Pressure, ProcKey, Sample, Sensors, Ticks, TopReading};

const WINDOW: Nanos = SEC;
/// Unaccounted CPU time is a small difference between large sums, so it is
/// taken over a longer window. Also how long an exited process is remembered.
const SLOW_WINDOW: Nanos = 2 * SEC;
/// One point per second.
pub const HISTORY: usize = 120;
/// CPU time that belongs to no visible process is worth a row from here on;
/// less is within the error of comparing three clocks.
const UNSEEN: f64 = 0.1;
/// Using this much of a core counts as "pinning" it.
const PINNED: f64 = 0.9;
const PINNED_FOR: Nanos = 10 * SEC;
/// Our own use is small, and jumps when `top` reports.
const OWN_WINDOW: Nanos = 10 * SEC;

/// Counter readings over time. Always holds one point older than the window.
struct Series<T> {
    points: VecDeque<(Nanos, T)>,
}

impl<T: Copy> Series<T> {
    fn new() -> Self {
        Series {
            points: VecDeque::new(),
        }
    }
    fn push(&mut self, at: Nanos, value: T, keep: Nanos) {
        self.points.push_back((at, value));
        while self.points.len() > 2 && at.saturating_sub(self.points[1].0) >= keep {
            self.points.pop_front();
        }
    }
    fn last(&self) -> Option<(Nanos, T)> {
        self.points.back().copied()
    }
    /// The newest point at least `window` before `end`, or the oldest there is.
    fn base(&self, end: Nanos, window: Nanos) -> Option<(Nanos, T)> {
        let older = |p: &&(Nanos, T)| end.saturating_sub(p.0) >= window;
        self.points
            .iter()
            .rev()
            .find(older)
            .or(self.points.front())
            .copied()
    }
}

fn seconds(n: Nanos) -> f64 {
    n as f64 / 1e9
}

/// Per second, or `None` without two readings to compare.
fn rate(series: &Series<Flow>, window: Nanos) -> Option<(f64, f64)> {
    let (t1, b) = series.last()?;
    let (t0, a) = series.base(t1, window)?;
    let secs = seconds(t1.saturating_sub(t0));
    (secs > 0.0).then(|| {
        (
            b.read.saturating_sub(a.read) as f64 / secs,
            b.written.saturating_sub(a.written) as f64 / secs,
        )
    })
}

/// Where a process's CPU and disk figures come from.
#[derive(Clone, Copy, PartialEq)]
enum Source {
    /// Its own counters.
    Itself,
    /// Its coalition's counters; the kernel refuses its own.
    Coalition(u64),
    /// Nothing but `top`'s last report. Rare: a process of another user among
    /// ours, such as one started with sudo.
    Top,
}

struct Shared {
    cpu: Series<u64>,
    disk: Series<Flow>,
    members: Vec<ProcKey>,
    last_seen: Nanos,
}

impl Shared {
    fn cores(&self, window: Nanos) -> Option<f64> {
        let (t1, b) = self.cpu.last()?;
        let (t0, a) = self.cpu.base(t1, window)?;
        let secs = seconds(t1.saturating_sub(t0));
        (secs > 0.0).then(|| b.saturating_sub(a) as f64 / 1e9 / secs)
    }

    /// How much of the total is this member's. Exact when it is alone, which
    /// most are; otherwise split the way `top` last saw it.
    fn share(&self, key: ProcKey, top: &Map<i32, f64>) -> f64 {
        if self.members.len() == 1 {
            return 1.0;
        }
        let of = |k: &ProcKey| top.get(&k.pid).copied().unwrap_or(0.0);
        let total: f64 = self.members.iter().map(of).sum();
        if total > 0.0 {
            return of(&key) / total;
        }
        // Until then it goes to the service the coalition was made for,
        // which is its oldest member.
        let oldest = self.members.iter().min_by_key(|k| (k.start_us, k.pid));
        f64::from(u8::from(oldest == Some(&key)))
    }
}

struct Tracked {
    identity: Arc<Identity>,
    cpu: Series<u64>,
    disk: Series<Flow>,
    memory: Option<u64>,
    source: Source,
    /// Last sample before it appeared: it had used nothing then.
    born_after: Option<Nanos>,
    exited: bool,
    last_seen: Nanos,
}

impl Tracked {
    fn push_cpu(&mut self, at: Nanos, ns: u64) {
        if let Some((t, last)) = self.cpu.last() {
            if at <= t {
                return;
            }
            if ns < last {
                self.cpu = Series::new(); // a reused pid slipped through
            }
        } else if let Some(birth) = self.born_after {
            self.cpu.push(birth.min(at), 0, SLOW_WINDOW);
        }
        self.cpu.push(at, ns, SLOW_WINDOW);
    }

    /// The latest reading, the one to compare it with, and the seconds between.
    fn span<T: Copy + PartialEq>(
        &self,
        series: &Series<T>,
        now: Nanos,
        watching_since: Nanos,
        window: Nanos,
    ) -> Option<(T, T, f64)> {
        let (last_at, last) = series.last()?;
        // Counters only grow, so this one has not moved in all that time: true
        // of most processes, and of all windows.
        let (first_at, first) = *series.points.front()?;
        if first == last && first_at < last_at {
            return Some((last, last, 1.0));
        }
        // An exited process has used nothing since, so its share fades out.
        let end = if self.exited { now } else { last_at };
        let (from, base) = series.base(end, window)?;
        // A process younger than the window used nothing for the rest of it.
        let from = match self.born_after {
            Some(b) if from <= b => from.min(end.checked_sub(window)?.max(watching_since)),
            _ => from,
        };
        let secs = seconds(end.saturating_sub(from));
        (secs > 0.0).then_some((last, base, secs))
    }

    /// Cores used over `window`; 1.0 is one core kept busy the whole time.
    fn cores(&self, now: Nanos, watching_since: Nanos, window: Nanos) -> Option<f64> {
        let (last, base, secs) = self.span(&self.cpu, now, watching_since, window)?;
        Some(last.saturating_sub(base) as f64 / 1e9 / secs)
    }

    /// Bytes per second, read plus written.
    fn disk_rate(&self, now: Nanos, watching_since: Nanos) -> Option<f64> {
        let (last, base, secs) = self.span(&self.disk, now, watching_since, WINDOW)?;
        let sum = |f: Flow| f.read + f.written;
        Some(sum(last).saturating_sub(sum(base)) as f64 / secs)
    }
}

/// One live process, ready to show.
#[derive(Clone)]
pub struct Proc {
    pub key: ProcKey,
    pub identity: Arc<Identity>,
    /// Cores in use. `None` is "macOS won't say", never zero.
    pub cpu: Option<f64>,
    /// The CPU figure is what is left over, not a measurement.
    pub estimated: bool,
    pub memory: Option<u64>,
    /// Bytes per second, read plus written.
    pub disk: Option<f64>,
    pub exited: bool,
}

/// Everything the screen shows for one instant.
#[derive(Clone, Default)]
pub struct View {
    /// 0.0..=1.0 per core, by logical cpu id.
    pub cores: Vec<f64>,
    pub memory: Memory,
    pub load: [f64; 3],
    pub gpu: Option<Gpu>,
    pub disk: Option<(f64, f64)>,
    pub net: Option<(f64, f64)>,
    pub space: Option<(u64, u64)>,
    pub procs: Vec<Proc>,
    /// All of `procs`, by app.
    pub groups: Vec<Group>,
    /// Cores wut itself is using, helpers included.
    pub own: f64,
    pub history: History,
    pub verdict: Vec<Remark>,
    pub heat: Arc<Heat>,
}

impl View {
    #[cfg(test)]
    pub fn of(procs: Vec<Proc>) -> Self {
        View {
            groups: group(&procs, |_| true),
            procs,
            ..View::default()
        }
    }
    pub fn busy_cores(&self) -> f64 {
        self.cores.iter().sum()
    }
    pub fn cpu(&self) -> f64 {
        self.busy_cores() / self.cores.len().max(1) as f64
    }
    pub fn process_count(&self) -> usize {
        self.procs
            .iter()
            .filter(|p| !p.exited && !p.estimated)
            .count()
    }
}

/// One value per second, oldest first.
#[derive(Clone, Default)]
pub struct History {
    pub cpu: VecDeque<f64>,
    pub memory: VecDeque<f64>,
    pub gpu: VecDeque<f64>,
    pub disk: VecDeque<f64>,
    pub net: VecDeque<f64>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Calm,
    Notice,
    Alarm,
}

/// A part of the headline.
#[derive(Clone, PartialEq, Debug)]
pub struct Remark {
    pub tone: Tone,
    pub text: String,
}

/// CPU, memory and disk summed over one app or program.
#[derive(Clone)]
pub struct Group {
    pub name: Arc<str>,
    /// Where its processes are in the list it was made from, busiest first.
    pub members: Vec<u32>,
    pub alive: usize,
    pub cpu: Option<f64>,
    pub memory: Option<u64>,
    pub disk: Option<f64>,
}

/// Sums what is known; `None` only when nothing is.
fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a + b),
        (a, b) => a.or(b),
    }
}

pub fn group(procs: &[Proc], shown: impl Fn(&Proc) -> bool) -> Vec<Group> {
    let mut index: Map<&str, usize> = Map::default();
    index.reserve(procs.len() / 2);
    let mut groups: Vec<Group> = Vec::new();
    for (at, p) in procs.iter().enumerate().filter(|(_, p)| shown(p)) {
        let name = &p.identity.group;
        let i = *index.entry(name).or_insert_with(|| {
            groups.push(Group {
                name: name.clone(),
                members: Vec::new(),
                alive: 0,
                cpu: None,
                memory: None,
                disk: None,
            });
            groups.len() - 1
        });
        let g = &mut groups[i];
        g.members.push(at as u32);
        g.alive += usize::from(!p.exited);
        g.cpu = add(g.cpu, p.cpu);
        g.memory = add(g.memory, p.memory);
        g.disk = add(g.disk, p.disk);
    }
    for g in &mut groups {
        g.members.sort_by(|a, b| {
            let (a, b) = (&procs[*a as usize], &procs[*b as usize]);
            b.cpu
                .unwrap_or(0.0)
                .total_cmp(&a.cpu.unwrap_or(0.0))
                .then(b.memory.cmp(&a.memory))
        });
    }
    groups
}

pub struct Model {
    clock: Option<Clock>,
    first: Option<Nanos>,
    previous: Option<Nanos>,
    tracked: Map<ProcKey, Tracked>,
    shared: Map<u64, Shared>,
    cores: Vec<Series<Ticks>>,
    disk: Series<Flow>,
    net: Series<Flow>,
    gpu: VecDeque<(Nanos, Gpu)>,
    own: Series<u64>,
    history: History,
    history_at: Option<Nanos>,
    pinned_since: Map<String, Nanos>,
    top: TopReading,
    unseen: Arc<Identity>,
    heat: Arc<Heat>,
    temperatures: heat::Memory,
}

impl Model {
    /// `sees_everything`: see `Host`.
    pub fn new(sees_everything: bool) -> Self {
        let (unseen, why) = if sees_everything {
            ("short-lived processes", "gone before they could be seen")
        } else {
            (
                "hidden processes",
                "outside this container, or not ours to see",
            )
        };
        Model {
            clock: None,
            first: None,
            previous: None,
            tracked: Map::default(),
            shared: Map::default(),
            cores: Vec::new(),
            disk: Series::new(),
            net: Series::new(),
            gpu: VecDeque::new(),
            own: Series::new(),
            history: History::default(),
            history_at: None,
            pinned_since: Map::default(),
            top: TopReading {
                memory: Map::default(),
                cpu: Map::default(),
            },
            unseen: Arc::new(Identity {
                group: unseen.into(),
                name: unseen.into(),
                detail: why.into(),
                ..Identity::default()
            }),
            heat: Arc::default(),
            temperatures: heat::Memory::default(),
        }
    }

    pub fn sensors(&mut self, reading: Sensors) {
        self.heat = Arc::new(self.temperatures.take(reading, Instant::now()));
    }

    /// Lowest and highest temperatures start again from here.
    pub fn forget_extremes(&mut self) -> Arc<Heat> {
        self.heat = Arc::new(self.temperatures.forget(&self.heat));
        self.heat.clone()
    }

    pub fn top(&mut self, reading: TopReading) {
        self.top = reading;
    }

    pub fn sample(&mut self, s: Sample, own_cpu_ns: u64) -> View {
        let now = self.clock.get_or_insert(Clock::from(s.at)).at(s.at);
        let first = *self.first.get_or_insert(now);
        self.track(&s, now);

        self.cores.resize_with(s.cores.len(), Series::new);
        for (series, ticks) in self.cores.iter_mut().zip(&s.cores) {
            series.push(now, *ticks, SLOW_WINDOW);
        }
        let share = |series: &Series<Ticks>, window| {
            let (_, b) = series.last()?;
            let (_, a) = series.base(now, window)?;
            let total = b.total.saturating_sub(a.total);
            (total > 0).then(|| b.busy.saturating_sub(a.busy) as f64 / total as f64)
        };
        // Handling interrupts keeps a core busy but is no process's doing.
        let owned = |series: &Series<Ticks>| {
            let (_, b) = series.last()?;
            let (_, a) = series.base(now, SLOW_WINDOW)?;
            let total = b.total.saturating_sub(a.total);
            let owned = |t: Ticks| t.busy - t.interrupts;
            (total > 0).then(|| owned(b).saturating_sub(owned(a)) as f64 / total as f64)
        };
        let cores: Vec<f64> = self
            .cores
            .iter()
            .map(|c| share(c, WINDOW).unwrap_or(0.0))
            .collect();
        let slow_busy: f64 = self.cores.iter().map(|c| owned(c).unwrap_or(0.0)).sum();

        if let Some(f) = s.disk {
            // An ejected drive takes its counters with it; start over.
            if self
                .disk
                .last()
                .is_some_and(|(_, l)| f.read < l.read || f.written < l.written)
            {
                self.disk = Series::new();
            }
            self.disk.push(now, f, WINDOW);
        }
        if let Some(f) = s.net {
            self.net.push(now, f, WINDOW);
        }
        if let Some(g) = s.gpu {
            self.gpu.push_back((now, g));
            while self.gpu.front().is_some_and(|(t, _)| now - *t >= WINDOW) {
                self.gpu.pop_front();
            }
        }
        self.own.push(now, own_cpu_ns, OWN_WINDOW);

        let mut procs = self.procs(now, first);
        self.account_for_the_rest(&mut procs, slow_busy, now, first);
        // `top` is still running, so its CPU time is not in our own yet.
        let me = std::process::id() as i32;
        let top: f64 = procs
            .iter()
            .filter(|p| p.identity.ppid == me && &*p.identity.name == "top")
            .filter_map(|p| p.cpu)
            .sum();

        let own = self.own.base(now, OWN_WINDOW).zip(self.own.last());
        let mut view = View {
            cores,
            memory: s.memory,
            load: s.load,
            gpu: self.gpu.back().map(|(_, latest)| Gpu {
                busy: self.gpu.iter().map(|(_, g)| g.busy).sum::<f64>() / self.gpu.len() as f64,
                memory: latest.memory,
                memory_total: latest.memory_total,
            }),
            disk: rate(&self.disk, WINDOW),
            net: rate(&self.net, WINDOW),
            space: s.space,
            procs,
            own: top
                + own.map_or(0.0, |((t0, a), (t1, b))| {
                    (b - a) as f64 / 1e9 / seconds(t1 - t0).max(0.001)
                }),
            ..View::default()
        };
        self.remember(&view, now);
        view.history = self.history.clone();
        view.groups = group(&view.procs, |_| true);
        view.heat = self.heat.clone();
        let pinned = self.pinned(&view, now);
        view.verdict = verdict(&view, pinned);
        self.previous = Some(now);
        view
    }

    fn track(&mut self, s: &Sample, now: Nanos) {
        for c in &s.coalitions {
            let shared = self.shared.entry(c.id).or_insert_with(|| Shared {
                cpu: Series::new(),
                disk: Series::new(),
                members: Vec::new(),
                last_seen: now,
            });
            if c.fresh {
                shared.cpu.push(now, c.cpu_ns, SLOW_WINDOW);
                shared.disk.push(now, c.disk, WINDOW);
            }
            shared.members.clear();
            shared.last_seen = now;
        }
        self.shared.retain(|_, c| c.last_seen == now);
        for p in &s.procs {
            let t = self.tracked.entry(p.key).or_insert_with(|| Tracked {
                identity: p.identity.clone(),
                cpu: Series::new(),
                disk: Series::new(),
                memory: None,
                source: Source::Top,
                born_after: self.previous,
                exited: false,
                last_seen: now,
            });
            // Counting references a thousand times costs more than comparing.
            if !Arc::ptr_eq(&t.identity, &p.identity) {
                t.identity = p.identity.clone();
            }
            t.last_seen = now;
            t.source = match (p.usage, p.coalition) {
                (Some(_), _) => Source::Itself,
                (None, Some(id)) => Source::Coalition(id),
                (None, None) => Source::Top,
            };
            if let Some(c) = p.coalition.and_then(|id| self.shared.get_mut(&id)) {
                c.members.push(p.key);
            }
            if let Some(u) = p.usage.filter(|_| p.fresh) {
                t.push_cpu(now, u.cpu_ns);
                if let Some(disk) = u.disk {
                    if let (None, Some(birth)) = (t.disk.last(), t.born_after) {
                        t.disk.push(birth, Flow::default(), WINDOW);
                    }
                    t.disk.push(now, disk, WINDOW);
                }
                t.memory = Some(u.footprint);
            } else if p.usage.is_some() {
                // Nothing new.
            } else if let Some(m) = self.top.memory.get(&p.key.pid) {
                t.memory = Some(*m);
            }
        }
        // What a process did right before exiting still happened. Without this,
        // a build made of short-lived compilers looks idle.
        self.tracked.retain(|_, t| {
            t.exited = t.last_seen != now;
            now - t.last_seen < SLOW_WINDOW
        });
    }

    fn procs(&self, now: Nanos, first: Nanos) -> Vec<Proc> {
        self.tracked
            .iter()
            .filter_map(|(key, t)| {
                let (cpu, disk) = match t.source {
                    Source::Itself => (t.cores(now, first, WINDOW), t.disk_rate(now, first)),
                    _ if t.exited => (None, None),
                    Source::Top => (self.top.cpu.get(&key.pid).copied(), None),
                    Source::Coalition(id) => {
                        let c = self.shared.get(&id)?;
                        let share = c.share(*key, &self.top.cpu);
                        // Nothing says how a coalition's disk use divides.
                        let alone = c.members.len() == 1;
                        let disk = rate(&c.disk, WINDOW).filter(|_| alone).map(|(r, w)| r + w);
                        (c.cores(WINDOW).map(|total| total * share), disk)
                    }
                };
                if t.exited && cpu.unwrap_or(0.0) < 0.001 && disk.unwrap_or(0.0) < 1000.0 {
                    return None;
                }
                Some(Proc {
                    key: *key,
                    identity: t.identity.clone(),
                    cpu,
                    estimated: false,
                    memory: t.memory.filter(|_| !t.exited),
                    disk,
                    exited: t.exited,
                })
            })
            .collect()
    }

    /// Gives whatever the cores were busy with that has no owner a row of its own. That is work by processes that
    /// started and finished between two samples, typical of builds and scripts;
    /// leaving it out would make the list quietly not add up.
    fn account_for_the_rest(&self, procs: &mut Vec<Proc>, busy: f64, now: Nanos, first: Nanos) {
        // Without the kernel's share the difference would say nothing. (Linux
        // has no process 0; its kernel threads are processes like any other.)
        if procs.is_empty() || procs.iter().any(|p| p.key.pid == 0 && p.cpu.is_none()) {
            return;
        }
        let own = self.tracked.iter().filter_map(|(key, t)| match t.source {
            Source::Itself => t.cores(now, first, SLOW_WINDOW),
            Source::Top if !t.exited => self.top.cpu.get(&key.pid).copied(),
            _ => None,
        });
        let shared = self.shared.values().filter_map(|c| c.cores(SLOW_WINDOW));
        let unseen = busy - own.sum::<f64>() - shared.sum::<f64>();
        if unseen >= UNSEEN {
            procs.push(Proc {
                key: ProcKey {
                    pid: -1,
                    start_us: 0,
                },
                identity: self.unseen.clone(),
                cpu: Some(unseen),
                estimated: true,
                memory: None,
                disk: None,
                exited: false,
            });
        }
    }

    fn remember(&mut self, v: &View, now: Nanos) {
        // The first sample has nothing to compare against yet.
        if self.previous.is_none() || self.history_at.is_some_and(|t| now - t < 995 * MS) {
            return;
        }
        self.history_at = Some(now);
        let sum = |f: Option<(f64, f64)>| f.map_or(0.0, |(a, b)| a + b);
        let h = &mut self.history;
        for (series, value) in [
            (&mut h.cpu, v.cpu()),
            (
                &mut h.memory,
                v.memory.used() as f64 / v.memory.total.max(1) as f64,
            ),
            (&mut h.gpu, v.gpu.map_or(0.0, |g| g.busy)),
            (&mut h.disk, sum(v.disk)),
            (&mut h.net, sum(v.net)),
        ] {
            series.push_back(value);
            if series.len() > HISTORY {
                series.pop_front();
            }
        }
    }

    /// The program that has kept at least one core busy the longest.
    fn pinned(&mut self, v: &View, now: Nanos) -> Option<(String, Duration)> {
        let hot: Set<&str> = v
            .groups
            .iter()
            .filter(|g| g.cpu.unwrap_or(0.0) >= PINNED && !v.procs[g.members[0] as usize].estimated)
            .map(|g| &*g.name)
            .collect();
        self.pinned_since
            .retain(|name, _| hot.contains(name.as_str()));
        for name in hot {
            if !self.pinned_since.contains_key(name) {
                self.pinned_since.insert(name.to_string(), now);
            }
        }
        self.pinned_since
            .iter()
            .map(|(name, since)| (name, now - *since))
            .filter(|(_, d)| *d >= PINNED_FOR)
            .max_by_key(|(_, d)| *d)
            .map(|(name, d)| (name.clone(), Duration::from_nanos(d)))
    }
}

/// The answer to "wut is going on?", most important fact first.
fn verdict(v: &View, pinned: Option<(String, Duration)>) -> Vec<Remark> {
    use crate::format::{bytes, duration};
    let mut out = Vec::new();
    let mut say = |tone, text| out.push(Remark { tone, text });

    let busy = v.busy_cores();
    let (tone, state) = match v.cpu() {
        c if c < 0.10 => (Tone::Calm, "CPU nearly idle"),
        c if c < 0.50 => (Tone::Calm, "CPU has room"),
        c if c < 0.85 => (Tone::Notice, "CPU busy"),
        _ => (Tone::Alarm, "CPU maxed out"),
    };
    let top = v.groups.iter().max_by(|a, b| {
        a.cpu
            .unwrap_or(0.0)
            .total_cmp(&b.cpu.unwrap_or(0.0))
            .then(b.name.cmp(&a.name))
    });
    let culprit = top
        .and_then(|g| Some((&g.name, g.cpu?)))
        .filter(|(_, c)| *c >= 0.5);
    say(
        tone,
        match culprit {
            Some((name, c)) if c >= busy / 2.0 => format!("{state}, mostly {name}"),
            Some((name, _)) => format!("{state}, led by {name}"),
            None => state.to_string(),
        },
    );
    if let Some((name, time)) = pinned {
        say(
            Tone::Notice,
            format!("{name} has kept a core busy for {}", duration(time)),
        );
    }

    let hog = v
        .groups
        .iter()
        .filter(|g| g.memory.is_some())
        .max_by_key(|g| g.memory);
    let hog = hog.map_or(String::new(), |g| {
        format!(", {} holds {}", g.name, bytes(g.memory.unwrap_or(0)))
    });
    match v.memory.pressure {
        Pressure::Normal => say(Tone::Calm, "memory fine".into()),
        Pressure::Warning => say(Tone::Notice, format!("memory tight{hog}")),
        Pressure::Critical => say(Tone::Alarm, format!("memory exhausted{hog}")),
    }
    if let Some((free, total)) = v.space {
        if (free as f64) < total as f64 * 0.05 {
            say(
                Tone::Notice,
                format!(
                    "disk nearly full, {} left",
                    crate::format::decimal(free as f64)
                ),
            );
        }
    }
    out.extend(v.heat.trouble(&v.groups));
    // Problems first; the sort is stable, so equals keep their order.
    out.sort_by_key(|r| match r.tone {
        Tone::Alarm => 0,
        Tone::Notice => 1,
        Tone::Calm => 2,
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::{Coalition, RawProc, Usage};

    const TICK: Duration = Duration::from_millis(250);

    fn key(pid: i32) -> ProcKey {
        ProcKey { pid, start_us: 1 }
    }

    fn raw(pid: i32, name: &str, cpu_ms: Option<u64>) -> RawProc {
        RawProc {
            key: key(pid),
            identity: Arc::new(Identity {
                group: name.into(),
                name: name.into(),
                ..Identity::default()
            }),
            usage: cpu_ms.map(|ms| Usage {
                cpu_ns: ms * 1_000_000,
                footprint: 1 << 20,
                disk: Some(Flow::default()),
            }),
            fresh: cpu_ms.is_some(),
            coalition: None,
        }
    }

    /// `busy_ms` is per core, cumulative, on a two-core machine.
    fn sample(at: Instant, elapsed_ms: u64, busy_ms: u64, procs: Vec<RawProc>) -> Sample {
        let t = Ticks {
            busy: busy_ms,
            total: elapsed_ms,
            interrupts: 0,
        };
        Sample {
            at,
            cores: vec![t, t],
            memory: Memory {
                total: 100,
                app: 50,
                ..Memory::default()
            },
            load: [0.0; 3],
            disk: None,
            net: None,
            gpu: None,
            space: None,
            procs,
            coalitions: Vec::new(),
        }
    }

    fn cpu(v: &View, pid: i32) -> Option<f64> {
        v.procs
            .iter()
            .find(|p| p.key.pid == pid)
            .and_then(|p| p.cpu)
    }

    #[track_caller]
    fn close(got: Option<f64>, want: f64) {
        let got = got.expect("a known value");
        assert!((got - want).abs() < 0.01, "got {got}, want {want}");
    }

    #[test]
    fn cpu_is_measured_over_real_time_not_the_nominal_interval() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        m.sample(sample(t0, 0, 0, vec![raw(1, "a", Some(500))]), 0);
        // The machine was slow and the sample came late: 200 ms of work in 400 ms.
        let late = t0 + Duration::from_millis(400);
        let v = m.sample(sample(late, 400, 0, vec![raw(1, "a", Some(700))]), 0);
        close(cpu(&v, 1), 0.5);
    }

    #[test]
    fn the_first_sample_claims_nothing() {
        let v =
            Model::new(true).sample(sample(Instant::now(), 0, 0, vec![raw(1, "a", Some(9))]), 0);
        assert_eq!(cpu(&v, 1), None);
    }

    /// The collector reads idle processes less often, and says so.
    #[test]
    fn use_found_late_is_spread_over_the_time_it_can_have_happened_in() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        // Idle, and last read at 2 s. Then it keeps a core busy from 2.6 s on,
        // which is noticed at 3 s.
        let used = |ms: u64| ms.saturating_sub(2600);
        for i in 0..=20u64 {
            let ms = i * 250;
            let mut p = raw(1, "a", Some(used(ms)));
            if (2001..3000).contains(&ms) {
                p = raw(1, "a", Some(0));
                p.fresh = false;
            }
            let v = m.sample(sample(t0 + TICK * i as u32, ms, 0, vec![p]), 0);
            let got = cpu(&v, 1);
            assert!(got.unwrap_or(0.0) <= 1.0, "{got:?} at {ms}");
            match ms {
                1..3000 => close(got, 0.0),
                4000.. => close(got, 1.0),
                _ => {}
            }
        }
    }

    fn coalition(id: u64, cpu_ms: u64) -> Coalition {
        Coalition {
            id,
            fresh: true,
            cpu_ns: cpu_ms * 1_000_000,
            disk: Flow::default(),
        }
    }

    #[test]
    fn refused_processes_are_unknown_without_another_source() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        for i in 0..9 {
            let s = sample(
                t0 + TICK * i,
                250 * u64::from(i),
                0,
                vec![raw(7, "w", None)],
            );
            let v = m.sample(s, 0);
            assert_eq!(
                (cpu(&v, 7), v.procs[0].memory, v.procs[0].disk),
                (None, None, None)
            );
        }
        m.top(TopReading {
            memory: Map::from_iter([(7, 42)]),
            cpu: Map::from_iter([(7, 0.3)]),
        });
        let v = m.sample(sample(t0 + TICK * 9, 2250, 0, vec![raw(7, "w", None)]), 0);
        close(cpu(&v, 7), 0.3);
        assert_eq!(v.procs[0].memory, Some(42));
    }

    #[test]
    fn a_coalition_speaks_for_its_only_member_and_is_split_between_several() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let step = |m: &mut Model, i: u64| {
            let mut procs = vec![
                raw(0, "kernel", None),
                raw(1, "launchd", None),
                raw(7, "w", None),
            ];
            for (p, id) in procs.iter_mut().zip([1, 1, 2]) {
                p.coalition = Some(id);
            }
            let mut s = sample(t0 + TICK * i as u32, 250 * i, 0, procs);
            // A long history must not count as recent use.
            s.coalitions = vec![
                coalition(1, 9_000_000 + 100 * i),
                coalition(2, 5000 + 50 * i),
            ];
            m.sample(s, 0)
        };
        let v = step(&mut m, 0);
        assert_eq!(cpu(&v, 7), None);
        let v = step(&mut m, 1);
        close(cpu(&v, 7), 0.2);
        // Before top has reported, all of it is the oldest member's.
        close(cpu(&v, 0), 0.4);
        close(cpu(&v, 1), 0.0);
        let find = |v: &View, pid| v.procs.iter().find(|p| p.key.pid == pid).unwrap().disk;
        assert_eq!((find(&v, 7), find(&v, 0)), (Some(0.0), None));
        m.top(TopReading {
            memory: Map::default(),
            cpu: Map::from_iter([(0, 0.3), (1, 0.1)]),
        });
        let v = step(&mut m, 2);
        close(cpu(&v, 0), 0.3);
        close(cpu(&v, 1), 0.1);
    }

    /// A build is hundreds of compilers that each live for a moment.
    #[test]
    fn work_done_by_processes_that_came_and_went_is_counted() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut last = View::default();
        for i in 0..20u32 {
            // A fresh pid every sample, each burning the full 250 ms.
            let p = raw(100 + i as i32, "rustc", Some(250));
            last = m.sample(sample(t0 + TICK * i, 250 * u64::from(i), 0, vec![p]), 0);
        }
        close(last.groups[0].cpu, 1.0);
        assert_eq!(last.groups[0].alive, 1);
    }

    #[test]
    fn a_reused_pid_is_a_different_process() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        m.sample(sample(t0, 0, 0, vec![raw(5, "old", Some(90_000))]), 0);
        m.sample(
            sample(t0 + TICK, 250, 0, vec![raw(5, "old", Some(90_000))]),
            0,
        );
        let mut new = raw(5, "new", Some(25));
        new.key.start_us = 2;
        let v = m.sample(sample(t0 + TICK * 2, 500, 0, vec![new]), 0);
        assert_eq!(v.procs.len(), 1);
        close(cpu(&v, 5), 0.05); // 25 ms over the 500 ms we have watched
    }

    #[test]
    fn cpu_time_without_an_owner_is_shown_and_not_blamed_on_the_kernel() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut v = View::default();
        for i in 0..13u64 {
            // Two cores 50% busy = 1.0 cores: 0.4 process 1, 0.1 process 7,
            // 0.2 the kernel, so 0.3 went to something nobody saw.
            let mut procs = vec![
                raw(0, "kernel_task", None),
                raw(1, "a", Some(100 * i)),
                raw(7, "w", None),
            ];
            procs[0].coalition = Some(1);
            procs[2].coalition = Some(2);
            let mut s = sample(t0 + TICK * i as u32, 250 * i, 125 * i, procs);
            s.coalitions = vec![coalition(1, 50 * i), coalition(2, 25 * i)];
            v = m.sample(s, 0);
        }
        close(cpu(&v, 0), 0.2);
        close(cpu(&v, -1), 0.3);
        assert_eq!(v.process_count(), 3);
    }

    #[test]
    fn the_verdict_leads_with_the_problem_and_names_the_culprit() {
        let id = |n: &str| {
            Arc::new(Identity {
                group: n.into(),
                ..Identity::default()
            })
        };
        let proc = |n: &str, cpu, memory| Proc {
            key: key(1),
            identity: id(n),
            cpu: Some(cpu),
            estimated: false,
            memory: Some(memory),
            disk: None,
            exited: false,
        };
        let mut v = View {
            cores: vec![0.05; 10],
            ..View::default()
        };
        v.procs = vec![proc("rustc", 0.2, 1 << 30), proc("Chrome", 0.1, 8 << 30)];
        let read = |v: &mut View| {
            v.groups = group(&v.procs, |_| true);
            verdict(v, None)
                .into_iter()
                .map(|r| r.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(read(&mut v), ["CPU nearly idle", "memory fine"]);
        v.memory.pressure = Pressure::Critical;
        assert_eq!(read(&mut v)[0], "memory exhausted, Chrome holds 8.0 GB");
        v.memory.pressure = Pressure::Normal;
        v.cores = vec![0.95; 10];
        v.procs[0].cpu = Some(8.0);
        assert_eq!(read(&mut v)[0], "CPU maxed out, mostly rustc");
    }
}
