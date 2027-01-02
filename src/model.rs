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
use crate::sys::{
    Card, DriveUse, Facts, Flow, Footing, Gpu, Machine, Memory, Pressure, ProcKey, Sample, Sensors,
    Ticks,
};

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
/// Our own use is small, and comes in steps.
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

struct Tracked {
    identity: Arc<Identity>,
    cpu: Series<u64>,
    disk: Series<Flow>,
    gpu: Series<u64>,
    memory: Option<u64>,
    footing: Footing,
    facts: Facts,
    /// Its counters could be read in the last sample it was in.
    known: bool,
    /// As in `RawProc`.
    ended: bool,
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

    /// The share of the time that a GPU worked for it.
    fn gpu_share(&self, now: Nanos, watching_since: Nanos) -> Option<f64> {
        let (last, base, secs) = self.span(&self.gpu, now, watching_since, WINDOW)?;
        Some(last.saturating_sub(base) as f64 / 1e9 / secs)
    }

    /// Bytes per second, read plus written.
    fn disk_rate(&self, now: Nanos, watching_since: Nanos) -> Option<f64> {
        let (last, base, secs) = self.span(&self.disk, now, watching_since, WINDOW)?;
        let sum = |f: Flow| f.read + f.written;
        Some(sum(last).saturating_sub(sum(base)) as f64 / secs)
    }

    /// What the system refuses to tell. A figure can also be missing because there is
    /// nothing to tell: no rate after a single reading, and no memory of a process
    /// that has ended.
    fn withheld(&self) -> PerFigure {
        if self.ended {
            return PerFigure::default();
        }
        // `track` empties a series when it is refused a reading.
        PerFigure {
            cpu: !self.known,
            gpu: self.gpu.points.is_empty(),
            memory: (!self.known || self.footing == Footing::Refused) && !self.exited,
            disk: !self.known || self.disk.points.is_empty(),
        }
    }
}

/// Something that is true or not of each figure of a process or an app.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct PerFigure {
    pub cpu: bool,
    pub gpu: bool,
    pub memory: bool,
    pub disk: bool,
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
    /// 1.0 is a GPU that works for nobody else, and never rests.
    pub gpu: Option<f64>,
    pub memory: Option<u64>,
    /// That figure can be off by a good deal: see `Footing::Estimate`.
    pub memory_estimated: bool,
    /// Bytes per second, read plus written.
    pub disk: Option<f64>,
    /// `None` because the system refuses to tell, and not for want of a second reading
    /// or because it has ended.
    pub withheld: PerFigure,
    pub exited: bool,
    pub facts: Facts,
    /// CPU time it has used since it was started, in nanoseconds.
    pub cpu_ns: Option<u64>,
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
    /// Cores wut itself is using.
    pub own: f64,
    pub history: History,
    pub verdict: Vec<Remark>,
    pub heat: Arc<Heat>,
    /// Only if that was asked for, see `sys::Wants`.
    pub machine: Option<Parts>,
}

/// A machine part by part, see `sys::Machine`.
#[derive(Clone, Default)]
pub struct Parts {
    pub clock: Option<f64>,
    pub mounts: Vec<Mount>,
    pub links: Vec<Link>,
    pub cards: Vec<Card>,
}

#[derive(Clone)]
pub struct Mount {
    pub path: Arc<str>,
    pub listed: bool,
    pub space: Option<(u64, u64)>,
    /// Nothing if nobody counts, or there is only one reading yet.
    pub io: Option<Io>,
}

/// What a drive has been doing.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Io {
    /// Bytes per second.
    pub read: f64,
    pub written: f64,
    /// 0.0..=1.0 of the time.
    pub busy: f64,
}

#[derive(Clone)]
pub struct Link {
    pub name: Arc<str>,
    pub running: bool,
    pub address: Option<Arc<str>>,
    /// Since boot.
    pub total: Flow,
    /// Bytes per second, down and up.
    pub rate: Option<(f64, f64)>,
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

/// CPU, GPU, memory and disk summed over one app or program.
#[derive(Clone)]
pub struct Group {
    pub name: Arc<str>,
    /// Where its processes are in the list it was made from, busiest first.
    pub members: Vec<u32>,
    pub alive: usize,
    pub cpu: Option<f64>,
    pub gpu: Option<f64>,
    pub memory: Option<u64>,
    /// Some of the figures in that sum are estimates.
    pub memory_estimated: bool,
    pub disk: Option<f64>,
    /// The sum of only some of its processes, as the system withholds the figure of
    /// others: the app uses at least this much. Never set where nothing is known.
    pub partial: PerFigure,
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
                gpu: None,
                memory: None,
                memory_estimated: false,
                disk: None,
                partial: PerFigure::default(),
            });
            groups.len() - 1
        });
        let g = &mut groups[i];
        g.members.push(at as u32);
        g.alive += usize::from(!p.exited);
        g.cpu = add(g.cpu, p.cpu);
        g.gpu = add(g.gpu, p.gpu);
        g.memory = add(g.memory, p.memory);
        g.memory_estimated |= p.memory_estimated;
        g.disk = add(g.disk, p.disk);
        g.partial.cpu |= p.withheld.cpu;
        g.partial.gpu |= p.withheld.gpu;
        g.partial.memory |= p.withheld.memory;
        g.partial.disk |= p.withheld.disk;
    }
    for g in &mut groups {
        g.partial.cpu &= g.cpu.is_some();
        g.partial.gpu &= g.gpu.is_some();
        g.partial.memory &= g.memory.is_some();
        g.partial.disk &= g.disk.is_some();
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
    /// Since when it is known what each app uses, if it is. Nobody asks as long as that
    /// is not on the screen.
    apps_since: Option<Nanos>,
    drives: Map<Arc<str>, Series<DriveUse>>,
    links: Map<Arc<str>, Series<Flow>>,
    tracked: Map<ProcKey, Tracked>,
    cores: Vec<Series<Ticks>>,
    disk: Series<Flow>,
    net: Series<Flow>,
    gpu: VecDeque<(Nanos, Gpu)>,
    gpu_work: Series<u64>,
    own: Series<u64>,
    history: History,
    history_at: Option<Nanos>,
    pinned_since: Map<String, Nanos>,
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
            apps_since: None,
            drives: Map::default(),
            links: Map::default(),
            tracked: Map::default(),
            cores: Vec::new(),
            disk: Series::new(),
            net: Series::new(),
            gpu: VecDeque::new(),
            gpu_work: Series::new(),
            own: Series::new(),
            history: History::default(),
            history_at: None,
            pinned_since: Map::default(),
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

    pub fn sample(&mut self, s: Sample, own_cpu_ns: u64) -> View {
        let now = self.clock.get_or_insert(Clock::from(s.at)).at(s.at);
        let first = *self.first.get_or_insert(now);
        self.apps_since = match (self.apps_since, self.previous) {
            _ if !s.apps => None,
            // What there was before the first sample is not counted to begin with.
            (None, None) => Some(0),
            (None, Some(_)) => Some(now),
            (since, _) => since,
        };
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
        } else {
            self.disk = Series::new(); // or the last rate would stay for good
        }
        if let Some(f) = s.net {
            self.net.push(now, f, WINDOW);
        } else {
            self.net = Series::new();
        }
        if let Some(g) = s.gpu {
            self.gpu.push_back((now, g));
        }
        // A card can miss a reading, but not all of them for this long.
        while self.gpu.front().is_some_and(|(t, _)| now - *t >= WINDOW) {
            self.gpu.pop_front();
        }
        if let Some(ns) = s.gpu_ns {
            self.gpu_work.push(now, ns, WINDOW);
        }
        // Over the same time as for each process, so that those add up to this.
        let gpu_work = self.gpu_work.last().and_then(|(t1, b)| {
            let (t0, a) = self.gpu_work.base(t1, WINDOW)?;
            (t1 > t0).then(|| ((b - a) as f64 / 1e9 / seconds(t1 - t0)).min(1.0))
        });
        self.own.push(now, own_cpu_ns, OWN_WINDOW);

        let mut procs = self.procs(now, first);
        self.account_for_the_rest(&mut procs, slow_busy, now, first);
        let own = self.own.base(now, OWN_WINDOW).zip(self.own.last());
        let mut view = View {
            cores,
            memory: s.memory,
            load: s.load,
            gpu: self.gpu.back().map(|(_, latest)| Gpu {
                busy: gpu_work.unwrap_or_else(|| {
                    self.gpu.iter().map(|(_, g)| g.busy).sum::<f64>() / self.gpu.len() as f64
                }),
                memory: latest.memory,
                memory_total: latest.memory_total,
            }),
            disk: rate(&self.disk, WINDOW),
            net: rate(&self.net, WINDOW),
            space: s.space,
            machine: s.machine.map(|m| self.parts(m, now)),
            procs,
            own: own.map_or(0.0, |((t0, a), (t1, b))| {
                b.saturating_sub(a) as f64 / 1e9 / seconds(t1 - t0).max(0.001)
            }),
            ..View::default()
        };
        self.remember(&view, now);
        view.history = self.history.clone();
        view.groups = group(&view.procs, |_| true);
        view.heat = self.heat.clone();
        let pinned = self.pinned(&view, now);
        // One sample says nothing about the CPU, so there is nothing to say yet.
        if self.previous.is_some() {
            view.verdict = verdict(&view, pinned);
        }
        self.previous = Some(now);
        view
    }

    fn parts(&mut self, m: Machine, now: Nanos) -> Parts {
        // What is not there any more starts over when it comes back.
        let mounts = &m.mounts;
        self.drives
            .retain(|path, _| mounts.iter().any(|m| m.path == *path && m.io.is_some()));
        let links = &m.links;
        self.links
            .retain(|name, _| links.iter().any(|l| l.name == *name));
        let mounts = m.mounts.into_iter().map(|m| {
            let io = m.io.and_then(|io| {
                let series = self
                    .drives
                    .entry(m.path.clone())
                    .or_insert_with(Series::new);
                if series.last().is_some_and(|(_, l)| io.busy_ms < l.busy_ms) {
                    *series = Series::new(); // another drive
                }
                series.push(now, io, WINDOW);
                let (t1, b) = series.last()?;
                let (t0, a) = series.base(t1, WINDOW)?;
                let secs = seconds(t1.saturating_sub(t0));
                let per_second = |a: u64, b: u64| b.saturating_sub(a) as f64 / secs;
                (secs > 0.0).then(|| Io {
                    read: per_second(a.flow.read, b.flow.read),
                    written: per_second(a.flow.written, b.flow.written),
                    busy: (per_second(a.busy_ms, b.busy_ms) / 1000.0).min(1.0),
                })
            });
            Mount {
                path: m.path,
                listed: m.listed,
                space: m.space,
                io,
            }
        });
        let mounts = mounts.collect();
        let links = m.links.into_iter().map(|l| {
            let series = self.links.entry(l.name.clone()).or_insert_with(Series::new);
            let reset =
                |(_, last): (_, Flow)| l.flow.read < last.read || l.flow.written < last.written;
            if series.last().is_some_and(reset) {
                *series = Series::new();
            }
            series.push(now, l.flow, WINDOW);
            Link {
                rate: rate(series, WINDOW),
                name: l.name,
                running: l.running,
                address: l.address,
                total: l.flow,
            }
        });
        Parts {
            clock: m.clock,
            mounts,
            links: links.collect(),
            cards: m.cards,
        }
    }

    fn track(&mut self, s: &Sample, now: Nanos) {
        let apps_since = self.apps_since.unwrap_or(now);
        for p in &s.procs {
            let t = self.tracked.entry(p.key).or_insert_with(|| Tracked {
                identity: p.identity.clone(),
                cpu: Series::new(),
                disk: Series::new(),
                gpu: Series::new(),
                memory: None,
                footing: Footing::Sure,
                facts: p.facts,
                known: false,
                ended: false,
                born_after: self.previous,
                exited: false,
                last_seen: now,
            });
            // Counting references a thousand times costs more than comparing.
            if !Arc::ptr_eq(&t.identity, &p.identity) {
                t.identity = p.identity.clone();
            }
            t.last_seen = now;
            t.known = p.usage.is_some();
            t.facts = p.facts;
            // It had used nothing when it was born, but by the time that somebody asked
            // it may have used a lot.
            let born = t.born_after.filter(|b| *b >= apps_since);
            t.ended = p.ended;
            // Others can change it, also while the process itself is idle.
            t.footing = p.footing;
            t.memory = match p.footing {
                Footing::Sure | Footing::Estimate => p.usage.map(|u| u.footprint),
                Footing::NotYet | Footing::Refused => None,
            };
            if let Some(u) = p.usage.filter(|_| p.fresh) {
                t.push_cpu(now, u.cpu_ns);
                match (u.disk, p.service_disk) {
                    (Some(disk), _) => {
                        if let (None, Some(birth)) = (t.disk.last(), born) {
                            t.disk.push(birth, Flow::default(), WINDOW);
                        }
                        t.disk.push(now, disk, WINDOW);
                    }
                    // Older than the process, so it did not start from zero.
                    (None, Some(disk)) => t.disk.push(now, disk, WINDOW),
                    (None, None) => t.disk = Series::new(),
                }
            }
            if let Some(ns) = p.gpu_ns {
                if let (None, Some(birth)) = (t.gpu.last(), born) {
                    t.gpu.push(birth, 0, WINDOW);
                }
                t.gpu.push(now, ns, WINDOW);
            } else {
                t.gpu = Series::new();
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
                let (cpu, disk) = if t.known {
                    (t.cores(now, first, WINDOW), t.disk_rate(now, first))
                } else {
                    (None, None)
                };
                let gpu = t.gpu_share(now, first);
                let used = |share: Option<f64>| share.unwrap_or(0.0) >= 0.001;
                if t.exited && !used(cpu) && !used(gpu) && disk.unwrap_or(0.0) < 1000.0 {
                    return None;
                }
                Some(Proc {
                    key: *key,
                    identity: t.identity.clone(),
                    cpu,
                    estimated: false,
                    gpu,
                    memory: t.memory.filter(|_| !t.exited),
                    memory_estimated: !t.exited && t.footing == Footing::Estimate,
                    disk,
                    withheld: t.withheld(),
                    exited: t.exited,
                    facts: t.facts,
                    cpu_ns: t.cpu.last().map(|(_, ns)| ns),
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
        let known = self.tracked.values().filter(|t| t.known);
        let own = known.filter_map(|t| t.cores(now, first, SLOW_WINDOW));
        let unseen = busy - own.sum::<f64>();
        if unseen >= UNSEEN {
            procs.push(Proc {
                key: ProcKey {
                    pid: -1,
                    start_us: 0,
                },
                identity: self.unseen.clone(),
                cpu: Some(unseen),
                estimated: true,
                gpu: None,
                memory: None,
                memory_estimated: false,
                disk: None,
                withheld: PerFigure::default(),
                exited: false,
                facts: Facts::default(),
                cpu_ns: None,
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
        let mark = match (g.memory_estimated, g.partial.memory) {
            (true, _) => "~",
            (_, true) => "≥",
            _ => "",
        };
        let memory = bytes(g.memory.unwrap_or(0));
        format!(", {} holds {mark}{memory}", g.name)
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
pub mod tests {
    use super::*;
    use crate::sys::{RawProc, Usage};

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
            ended: false,
            service_disk: None,
            gpu_ns: None,
            footing: Footing::Sure,
            facts: Facts::default(),
        }
    }

    /// `busy_ms` is per core, cumulative, on a two-core machine.
    pub fn sample(at: Instant, elapsed_ms: u64, busy_ms: u64, procs: Vec<RawProc>) -> Sample {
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
            gpu_ns: None,
            space: None,
            procs,
            machine: None,
            apps: true,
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
    fn a_core_is_as_busy_as_the_share_of_its_time_that_it_worked() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut at = |i: u64, cores: [(u64, u64); 3]| {
            let mut s = sample(t0 + TICK * i as u32, 0, 0, Vec::new());
            let ticks = |(busy, total)| Ticks {
                busy,
                total,
                interrupts: 0,
            };
            s.cores = cores.map(ticks).into();
            m.sample(s, 0)
        };
        // What they did before we looked does not count.
        at(0, [(900, 1000), (0, 1000), (500, 1000)]);
        let v = at(1, [(905, 1025), (25, 1025), (500, 1025)]);
        assert_eq!(v.cores, [0.2, 1.0, 0.0]);
        close(Some(v.busy_cores()), 1.2);
        close(Some(v.cpu()), 0.4);
    }

    #[test]
    fn a_core_is_as_busy_as_it_was_in_the_last_second() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        // Idle for three seconds, and never again.
        for i in 0..=20u64 {
            let ms = 250 * i;
            let s = sample(t0 + TICK * i as u32, ms, ms.saturating_sub(3000), vec![]);
            let v = m.sample(s, 0);
            let want = (ms.saturating_sub(3000) as f64 / 1000.0).min(1.0);
            close(Some(v.cores[0]), want);
        }
    }

    #[test]
    fn our_own_use_is_that_of_the_last_ten_seconds() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut own_ms = 0;
        let mut run = |samples: std::ops::Range<u32>, ms_each: u64| {
            let mut v = View::default();
            for i in samples {
                own_ms += ms_each;
                let s = sample(t0 + TICK * i, 250 * u64::from(i), 0, Vec::new());
                v = m.sample(s, own_ms * MS);
            }
            Some(v.own)
        };
        // 50 ms of every 250, then 200 of them: for five seconds, and for ten.
        close(run(0..60, 50), 0.2);
        close(run(60..80, 200), 0.5);
        close(run(80..100, 200), 0.8);
    }

    #[test]
    fn the_first_sample_claims_nothing() {
        let v =
            Model::new(true).sample(sample(Instant::now(), 0, 0, vec![raw(1, "a", Some(9))]), 0);
        assert_eq!(cpu(&v, 1), None);
        assert!(v.verdict.is_empty() && v.history.cpu.is_empty());
    }

    #[test]
    fn what_can_no_longer_be_read_is_unknown_and_not_what_it_was() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        // `count`: what the counters have reached, if they can be read.
        let mut at = |i: u64, count: Option<u64>| {
            let mut s = sample(t0 + TICK * i as u32, 250 * i, 0, vec![raw(1, "a", Some(0))]);
            let flow = count.map(|n| Flow {
                read: n,
                written: 2 * n,
            });
            let gpu = Gpu {
                busy: 0.5,
                ..Gpu::default()
            };
            (s.disk, s.net) = (flow, flow);
            s.gpu = count.map(|_| gpu);
            m.sample(s, 0)
        };
        at(0, Some(0));
        let v = at(1, Some(250));
        assert_eq!((v.disk, v.net), (Some((1000.0, 2000.0)), v.disk));
        assert_eq!(v.gpu.unwrap().busy, 0.5);
        let v = at(2, None);
        assert_eq!((v.disk, v.net), (None, None));
        assert!(v.gpu.is_some(), "one missed reading is no reason to jump");
        assert!((3..7).map(|i| at(i, None)).last().unwrap().gpu.is_none());
        // Back again: the time in between is not squeezed into one refresh.
        assert_eq!(at(7, Some(1750)).disk, None);
        assert_eq!(at(8, Some(2000)).disk, Some((1000.0, 2000.0)));
        // An ejected drive takes its counters with it.
        assert_eq!(at(9, Some(10)).disk, None);
    }

    #[test]
    fn a_program_that_keeps_a_core_busy_is_named_after_a_while() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut run = |from: u64, to: u64, stop: u64| {
            let mut v = View::default();
            for i in from..to {
                let p = raw(1, "loop", Some(250 * i.min(stop)));
                v = m.sample(sample(t0 + TICK * i as u32, 250 * i, 0, vec![p]), 0);
            }
            v.verdict.into_iter().map(|r| r.text).collect::<Vec<_>>()
        };
        let named = |texts: &[String]| {
            texts
                .iter()
                .any(|t| t.contains("loop has kept a core busy"))
        };
        assert!(!named(&run(0, 30, 60)));
        assert!(named(&run(30, 60, 60)));
        assert!(!named(&run(60, 70, 60)));
        assert_eq!(m.history.cpu.len(), 18); // one a second
    }

    #[test]
    fn lowest_and_highest_start_again_in_what_is_shown_too() {
        use crate::heat::tests::part;
        use crate::sys::Kind;
        let mut m = Model::new(true);
        for celsius in [40.0, 70.0, 50.0] {
            m.sensors(Sensors {
                parts: vec![part(Kind::Cpu, "CPU", None, &[("a", celsius)])],
                ..Sensors::default()
            });
        }
        let shown = |h: &Heat| (h.cpu().unwrap().heat.low, h.cpu().unwrap().heat.high);
        assert_eq!(shown(&m.heat), (40.0, 70.0));
        assert_eq!(shown(&m.forget_extremes()), (50.0, 50.0));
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

    #[test]
    fn a_process_that_cannot_be_read_is_unknown_also_if_it_once_could() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        for i in 0..9 {
            // It works until the third sample, and becomes a zombie then.
            let used = (i < 3).then_some(100 * u64::from(i));
            let s = sample(
                t0 + TICK * i,
                250 * u64::from(i),
                0,
                vec![raw(7, "w", used)],
            );
            let v = m.sample(s, 0);
            let p = &v.procs[0];
            match i {
                0 => assert_eq!(p.cpu, None),
                1 | 2 => close(p.cpu, 0.4),
                _ => assert_eq!((p.cpu, p.memory, p.disk), (None, None, None)),
            }
        }
    }

    /// Of the four ways not to know a figure only the refusal makes a sum incomplete.
    #[test]
    fn a_sum_is_partial_only_where_the_system_refuses() {
        let partial = PerFigure {
            cpu: true,
            memory: true,
            disk: true,
            gpu: true,
        };
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut step = |i: u64, others: Vec<RawProc>| {
            let mut procs = vec![raw(1, "app", Some(0))];
            procs[0].gpu_ns = Some(0);
            procs.extend(others);
            let v = m.sample(sample(t0 + TICK * i as u32, 250 * i, 0, procs), 0);
            v.groups.into_iter().next().unwrap()
        };
        let with = |pid, usage, gpu_ns, ended| {
            let mut p = raw(pid, "app", usage);
            (p.gpu_ns, p.ended) = (gpu_ns, ended);
            p
        };
        // Nothing to compare with yet, which is nobody's refusal.
        let g = step(0, vec![with(2, Some(0), Some(0), false)]);
        assert_eq!((g.cpu, g.disk), (None, None));
        assert_eq!(g.partial, PerFigure::default());
        // All of it is refused, the sum is still that of the other one.
        let g = step(1, vec![with(3, None, None, false)]);
        assert_eq!((g.cpu, g.gpu, g.disk), (Some(0.0), Some(0.0), Some(0.0)));
        assert_eq!((g.memory, g.partial), (Some(1 << 20), partial));
        // A zombie has no figures because it has nothing any more.
        let g = step(2, vec![with(3, None, None, true)]);
        assert_eq!(g.partial, PerFigure::default());
        // Only the disk use, as Linux does with the processes of others.
        let mut p = with(4, Some(0), Some(0), false);
        p.usage.as_mut().unwrap().disk = None;
        let g = step(3, vec![p]);
        let disk = PerFigure {
            disk: true,
            ..PerFigure::default()
        };
        assert_eq!(g.partial, disk);
        // One that is still listed for what it did before it exited.
        step(4, vec![with(5, Some(200), Some(0), false)]);
        let g = step(5, Vec::new());
        assert_eq!((g.members.len(), g.alive), (2, 1));
        assert_eq!(g.partial, PerFigure::default());
        // The same, but only what it did with the GPU was ever known. What it did
        // otherwise was kept from us; memory it has none.
        step(6, vec![with(6, None, Some(0), false)]);
        step(7, vec![with(6, None, Some(100 * MS), false)]);
        let g = step(8, Vec::new());
        assert_eq!(g.alive, 1);
        let rates = PerFigure {
            cpu: true,
            disk: true,
            ..PerFigure::default()
        };
        assert_eq!(g.partial, rates);
    }

    #[test]
    fn a_figure_of_memory_is_as_good_as_the_system_says() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut step = |i: u32, footing: Option<Footing>| {
            let mut procs = vec![raw(1, "app", Some(0))];
            procs.extend(footing.map(|footing| RawProc {
                footing,
                // Also while the process is idle and its counters are not read.
                fresh: [0, 4].contains(&i),
                ..raw(2, "app", Some(i as u64 * 50))
            }));
            let mut v = m.sample(sample(t0 + TICK * i, 250, 0, procs), 0);
            let g = v.groups.remove(0);
            v.procs.sort_by_key(|p| p.key);
            let mb = |m: Option<u64>| m.map(|m| m >> 20);
            let marks = (g.memory_estimated, g.partial.memory);
            (mb(v.procs[1].memory), mb(g.memory), marks)
        };
        let all = (Some(1), Some(2), (false, false));
        assert_eq!(step(0, Some(Footing::Sure)), all);
        let without = |marks| (None, Some(1), marks);
        assert_eq!(step(1, Some(Footing::NotYet)), without((false, false)));
        assert_eq!(step(2, Some(Footing::Refused)), without((false, true)));
        assert_eq!(step(3, Some(Footing::Sure)), all);
        let estimate = (Some(1), Some(2), (true, false));
        assert_eq!(step(4, Some(Footing::Estimate)), estimate);
        // One that is still listed for what it did has no memory to be unsure of.
        assert_eq!(step(5, None), without((false, false)));
    }

    #[test]
    fn where_nothing_is_known_there_is_no_sum_to_be_partial() {
        let mut m = Model::new(true);
        let all = vec![raw(1, "app", None), raw(2, "app", None)];
        let v = m.sample(sample(Instant::now(), 0, 0, all), 0);
        let g = &v.groups[0];
        assert_eq!((g.cpu, g.memory, g.disk), (None, None, None));
        assert_eq!(g.partial, PerFigure::default());
    }

    /// What a service has written before we looked is not what it does now.
    #[test]
    fn the_disk_use_of_a_service_counts_from_when_it_was_first_seen() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut step = |i: u64, there: bool, disk: Option<u64>| {
            let mut p = raw(7, "w", Some(0));
            p.usage.as_mut().unwrap().disk = None;
            p.service_disk = disk.map(|written| Flow { read: 0, written });
            let procs = if there { vec![p] } else { Vec::new() };
            let v = m.sample(sample(t0 + TICK * i as u32, 250 * i, 0, procs), 0);
            v.procs.first().and_then(|p| p.disk)
        };
        step(0, false, None); // so that the process is a new one
        assert_eq!(step(1, true, Some(9_000_000)), None);
        assert_eq!(step(2, true, Some(9_000_250)), Some(1000.0));
        // Another process joins the service: whose use it is cannot be told.
        assert_eq!(step(3, true, None), None);
        assert_eq!(step(4, true, None), None);
        assert_eq!(step(5, true, Some(9_900_000)), None);
        assert_eq!(step(6, true, Some(9_900_250)), Some(1000.0));
    }

    #[test]
    fn the_disk_use_of_a_process_is_what_it_reads_and_what_it_writes() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        let mut at = |i: u64, read, written| {
            let mut p = raw(1, "a", Some(0));
            p.usage.as_mut().unwrap().disk = Some(Flow { read, written });
            let v = m.sample(sample(t0 + TICK * i as u32, 250 * i, 0, vec![p]), 0);
            v.procs[0].disk
        };
        assert_eq!(at(0, 70_000, 9000), None);
        assert_eq!(at(1, 70_250, 9500), Some(3000.0));
        // Over the last half second: 250 bytes read and 1500 written.
        assert_eq!(at(2, 70_250, 10_500), Some(3500.0));
    }

    #[test]
    fn gpu_use_is_a_share_of_the_time_and_unknown_is_not_zero() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        // `ms`: what a GPU has worked for it, if that is known.
        let mut at = |i: u64, pid: i32, ms: Option<u64>| {
            let mut p = raw(pid, "game", Some(0));
            p.gpu_ns = ms.map(|ms| ms * MS);
            let v = m.sample(sample(t0 + TICK * i as u32, 250 * i, 0, vec![p]), 0);
            assert_eq!(v.groups[0].gpu, v.procs[0].gpu);
            v.procs[0].gpu
        };
        assert_eq!(at(0, 1, Some(0)), None); // nothing to compare with
        for i in 1..5 {
            close(at(i, 1, Some(0)), 0.0);
        }
        // It starts to work half of the time.
        close(at(5, 1, Some(125)), 0.125);
        for i in 6..8 {
            at(i, 1, Some(125 * (i - 4)));
        }
        close(at(8, 1, Some(500)), 0.5);
        assert_eq!(at(9, 1, None), None);
        assert_eq!(at(10, 1, None), None);
        // A new process: 100 ms of work since it appeared, over a second.
        close(at(11, 2, Some(100)), 0.1);
    }

    /// The driver's own figure is spoiled by whoever else reads it.
    #[test]
    fn what_the_apps_use_of_the_gpu_adds_up_to_the_whole() {
        let (mut m, t0) = (Model::new(true), Instant::now());
        for i in 0..12u64 {
            // At an uneven pace, as in real life.
            let ms = 250 * i + i % 3 * 40;
            let procs = [(1, ms / 2), (2, ms / 5)].map(|(pid, worked)| {
                let mut p = raw(pid, "a", Some(0));
                p.gpu_ns = Some(worked * MS);
                p
            });
            let mut s = sample(t0 + Duration::from_millis(ms), ms, 0, procs.into());
            s.gpu_ns = Some((ms / 2 + ms / 5) * MS);
            s.gpu = Some(Gpu::default()); // "0%"
            let v = m.sample(s, 0);
            if i > 0 {
                close(v.gpu.map(|g| g.busy), 0.7);
                close(v.groups[0].gpu, v.gpu.unwrap().busy);
            }
        }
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
            let procs = vec![
                raw(0, "kernel_task", Some(50 * i)),
                raw(1, "a", Some(100 * i)),
                raw(7, "w", Some(25 * i)),
            ];
            let s = sample(t0 + TICK * i as u32, 250 * i, 125 * i, procs);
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
            gpu: None,
            memory: Some(memory),
            memory_estimated: false,
            disk: None,
            withheld: PerFigure::default(),
            exited: false,
            facts: Facts::default(),
            cpu_ns: None,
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
        v.procs.push(proc("Chrome", 0.0, 0));
        v.procs[2].memory = None;
        v.procs[2].withheld.memory = true;
        assert_eq!(read(&mut v)[0], "memory exhausted, Chrome holds ≥8.0 GB");
        v.procs[1].memory_estimated = true;
        assert_eq!(read(&mut v)[0], "memory exhausted, Chrome holds ~8.0 GB");
        v.memory.pressure = Pressure::Normal;
        v.cores = vec![0.95; 10];
        v.procs[0].cpu = Some(8.0);
        assert_eq!(read(&mut v)[0], "CPU maxed out, mostly rustc");
    }
}
