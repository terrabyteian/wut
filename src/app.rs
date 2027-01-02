//! What the user is looking at: ranking, selection, filter, dialogs.
//! Knows nothing about the terminal beyond key codes.

use std::cmp::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent};

use crate::fast::{Map, Set};
use crate::heat::{Heat, Part};
use crate::model::{group, Group, PerFigure, Proc, View};

use crate::identity::clean;
use crate::monitor::{Monitor, Seen};
use crate::origin::{self, Mix};
use crate::sys::{Audience, Host, ProcKey, Wants};

/// Values move with every sample, rows only this often: a table that
/// reshuffles four times a second cannot be read.
const RERANK_EVERY: Duration = Duration::from_secs(1);
/// Between rankings, being out of order by this much (in cores or GPUs, and as a
/// ratio) re-ranks at once: a sorted column has to look sorted.
const GLARING: (f64, f64) = (0.05, 1.3);
/// Rows hold still this long after a key press, so the row you are reaching
/// for is the row you get.
const HOLD_AFTER_KEY: Duration = Duration::from_secs(4);
const NOTICE_FOR: Duration = Duration::from_secs(5);
/// A question has to be on screen this long before it takes an answer. Text that was
/// pasted or typed ahead comes within milliseconds, and somebody typing into the wrong
/// window leaves about a quarter of a second between keys. Reading the question and
/// deciding takes longer than this.
pub const READ_FIRST: Duration = Duration::from_millis(500);
/// Characters a paste can fill the filter up to: enough for a long path. The rest is
/// dropped. It would match nothing, and with a whole document in the filter every
/// frame takes seconds.
pub const FILTER_HOLDS: usize = 300;
/// Below 1% of a core a process is idle, and ranking idle ones by CPU would
/// only be ranking noise. They are ordered by memory instead. The same goes for
/// the GPU.
pub const IDLE: f64 = 0.01;

pub const INTERVALS_MS: [u64; 6] = [100, 200, 250, 500, 1000, 2000];
/// Everywhere but in the monitor.
pub const INTERVAL_MS: u64 = 250;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sort {
    Cpu,
    Gpu,
    Memory,
    Disk,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Pane {
    /// The machine at a glance, as btop shows it.
    Monitor,
    /// Who is using what.
    Usage,
    /// How hot it all is.
    Heat,
}

/// How often there is a new sample, and of what.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Pace {
    pub ms: u64,
    pub wants: Wants,
}

/// A part in the temperature pane, or one of its sensors.
pub type HeatKey = (Arc<str>, Option<Arc<str>>);

/// What is selected and opened in the temperature pane. Parts keep their order,
/// so there is no ranking to hold still.
#[derive(Default)]
pub struct HeatList {
    pub selected: Option<HeatKey>,
    pub scroll: usize,
    page: usize,
    open: Set<Arc<str>>,
}

impl HeatList {
    pub fn is_open(&self, part: &Part) -> bool {
        part.sensors.len() > 1 && self.open.contains(&part.name)
    }

    /// What there is a line for, top to bottom.
    pub fn rows(&self, heat: &Heat) -> Vec<HeatKey> {
        let mut rows = Vec::new();
        for p in &heat.parts {
            rows.push((p.name.clone(), None));
            if self.is_open(p) {
                let sensors = p.sensors.iter();
                rows.extend(sensors.map(|(s, _)| (p.name.clone(), Some(s.clone()))));
            }
        }
        rows
    }

    /// Called by the draw pass once it knows how many rows fit.
    pub fn set_page(&mut self, page: usize, heat: &Heat) {
        self.page = page.max(1);
        let rows = self.rows(heat);
        let at = |k: &HeatKey| rows.iter().position(|r| r == k);
        if let Some(i) = self.selected.as_ref().and_then(at) {
            self.scroll = self.scroll.clamp((i + 1).saturating_sub(self.page), i);
        }
        self.scroll = self.scroll.min(rows.len().saturating_sub(self.page));
    }

    fn step(&mut self, by: isize, heat: &Heat) {
        let rows = self.rows(heat);
        let at = |k: &HeatKey| rows.iter().position(|r| r == k);
        let next = match self.selected.as_ref().and_then(at) {
            Some(i) => i.saturating_add_signed(by),
            None => self.scroll,
        };
        self.selected = rows.get(next.min(rows.len().saturating_sub(1))).cloned();
    }

    fn set_open(&mut self, open: Option<bool>, heat: &Heat) {
        let Some((name, sensor)) = self.selected.clone() else {
            return;
        };
        let part = heat.parts.iter().find(|p| p.name == name);
        let is_open = part.is_some_and(|p| self.is_open(p));
        // Closing from inside a part closes it and lands on its header.
        if sensor.is_none() && open.unwrap_or(!is_open) {
            self.open.insert(name);
        } else if open != Some(true) {
            self.open.remove(&name);
            self.selected = Some((name, None));
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum RowKey {
    Group(Arc<str>),
    Proc(ProcKey),
}

#[derive(Clone)]
pub struct Row {
    pub key: RowKey,
    pub name: Arc<str>,
    /// Live processes in this row.
    pub count: usize,
    /// Shown underneath its opened group.
    pub child: bool,
    pub open: bool,
    /// It stands for programs in different places.
    pub mixed: bool,
    pub cpu: Option<f64>,
    pub estimated: bool,
    pub gpu: Option<f64>,
    pub memory: Option<u64>,
    pub memory_estimated: bool,
    pub disk: Option<f64>,
    /// As in `Group`.
    pub partial: PerFigure,
    /// Only when the row is a single process.
    pub pid: Option<i32>,
    /// Of its busiest process.
    pub user: Arc<str>,
    /// How many there are.
    pub users: usize,
    pub detail: Detail,
}

/// Turned into text only for the rows on screen.
#[derive(Clone)]
pub enum Detail {
    Text(Arc<str>),
    /// Which of a group's processes is doing most of the work.
    Mostly(i32, Arc<str>),
    Fixed(&'static str),
}

impl std::fmt::Display for Detail {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Detail::Text(s) => f.write_str(s),
            Detail::Mostly(pid, what) => write!(f, "mostly {pid} {what}"),
            Detail::Fixed(s) => f.write_str(s),
        }
    }
}

pub struct Confirm {
    pub name: Arc<str>,
    pub targets: Vec<ProcKey>,
    /// What the targets are, if not all the same.
    pub mix: Option<Mix>,
    /// It is in the frame that is being drawn. Set by the draw pass.
    pub painted: bool,
    /// Since when it has been on the terminal, if it is.
    seen: Option<Instant>,
}

/// What the event loop has to do after a key.
#[derive(PartialEq, Debug)]
pub enum Action {
    None,
    Quit,
    Suspend,
    /// Start lowest and highest temperatures again.
    ForgetExtremes,
    /// Show another pane.
    Show(Pane),
    Signal {
        name: Arc<str>,
        targets: Vec<ProcKey>,
        force: bool,
    },
    /// From the monitor, where any signal can be sent, to one process at a time.
    Send {
        target: ProcKey,
        signal: i32,
    },
    Renice {
        target: ProcKey,
        nice: i32,
    },
}

pub struct App {
    pub host: Host,
    pub view: View,
    pub pane: Pane,
    pub monitor: Monitor,
    pub heat: HeatList,
    pub rows: Vec<Row>,
    pub sort: Sort,
    /// One row per process instead of one per app.
    pub flat: bool,
    pub filter: String,
    pub typing: bool,
    pub selected: Option<RowKey>,
    pub scroll: usize,
    /// Rows that fit, written back by the last draw.
    pub page: usize,
    pub paused: bool,
    pub help: bool,
    /// Lines of the help above the screen, and how many there can be: the
    /// second is written back by the last draw.
    pub help_at: usize,
    help_end: usize,
    pub confirm: Option<Confirm>,
    pub interval_ms: u64,
    notice: Option<(String, Instant)>,
    open: Set<Arc<str>>,
    rank: Map<RowKey, usize>,
    ranked_at: Option<Instant>,
    key_at: Option<Instant>,
}

/// Whether this key ends wut whatever is on the screen, a question or a half-typed filter.
pub fn always_quits(key: &KeyEvent) -> bool {
    key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
}

impl App {
    pub fn new(host: Host, interval_ms: u64) -> Self {
        App {
            host,
            view: View::default(),
            pane: Pane::Usage,
            monitor: Monitor::default(),
            heat: HeatList::default(),
            rows: Vec::new(),
            sort: Sort::Cpu,
            flat: false,
            filter: String::new(),
            typing: false,
            selected: None,
            scroll: 0,
            page: 1,
            paused: false,
            help: false,
            help_at: 0,
            help_end: 0,
            confirm: None,
            interval_ms,
            notice: None,
            open: Set::default(),
            rank: Map::default(),
            ranked_at: None,
            key_at: None,
        }
    }

    pub fn pace(&self) -> Pace {
        match self.pane {
            Pane::Monitor => self.monitor.pace(),
            Pane::Usage | Pane::Heat => Pace {
                ms: self.interval_ms,
                wants: Wants::default(),
            },
        }
    }

    pub fn audience(&self) -> Audience {
        match self.pane {
            Pane::Monitor => self.monitor.audience(),
            Pane::Usage => Audience::Nobody,
            Pane::Heat => Audience::Everything,
        }
    }

    pub fn takes_mouse(&self) -> bool {
        self.pane == Pane::Monitor && self.monitor.look.settings.mouse
    }

    /// Whether there is a clock on the screen that is behind by now.
    pub fn clock_moved(&mut self) -> bool {
        self.pane == Pane::Monitor && self.monitor.clock_moved(&self.host)
    }

    /// When there will be something new to say by the clock on the screen, if it has one.
    pub fn clock_due(&self) -> Option<Duration> {
        let shown = self.pane == Pane::Monitor;
        shown.then(|| self.monitor.clock_due()).flatten()
    }

    fn go_to(&mut self, pane: Pane) {
        let before = std::mem::replace(&mut self.pane, pane);
        if before != pane && (before == Pane::Monitor || pane == Pane::Monitor) {
            // Nobody goes somewhere else to see what is not moving.
            self.paused = false;
            // Rows were not kept up to date meanwhile.
            self.refresh();
        }
    }

    pub fn update(&mut self, view: View, now: Instant) {
        let shown = self.pane == Pane::Monitor;
        let host = &self.host;
        self.monitor.update(Seen { view: &view, host }, shown, now);
        if shown {
            // What it knows of the apps is too little to rank them by.
            self.view = view;
            return;
        }
        if self.paused {
            return;
        }
        self.view = view;
        let held = self.selected.is_some()
            && self
                .key_at
                .is_some_and(|t| now.saturating_duration_since(t) < HOLD_AFTER_KEY);
        let due = self.ranked_at.is_none_or(|t| {
            now.saturating_duration_since(t) + Duration::from_millis(5) >= RERANK_EVERY
        });
        let free = !held && self.confirm.is_none();
        self.rebuild(due && free, free, now);
    }

    pub fn notice(&self, now: Instant) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|(_, t)| now.saturating_duration_since(*t) < NOTICE_FOR)
            .map(|(s, _)| s.as_str())
    }

    pub fn say(&mut self, text: String) {
        self.notice = Some((text, Instant::now()));
    }

    /// Called when a frame has reached the terminal: not before that can anybody have
    /// read what it asks.
    pub fn drawn(&mut self, now: Instant) {
        self.monitor.drawn(now);
        if let Some(c) = &mut self.confirm {
            let painted = std::mem::take(&mut c.painted);
            c.seen = c.seen.or(Some(now)).filter(|_| painted);
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        let key = self.selected.as_ref()?;
        self.rows.iter().position(|r| r.key == *key)
    }

    fn matches(&self, p: &Proc) -> bool {
        self.filter.is_empty() || self.matches_text(p, &self.filter.to_lowercase())
    }

    fn matches_text(&self, p: &Proc, needle: &str) -> bool {
        let id = &p.identity;
        [&id.group, &id.name, &id.detail, &id.user]
            .iter()
            .any(|s| s.to_lowercase().contains(needle))
            || p.key.pid.to_string() == needle
    }

    // ── Rows ──

    /// `may_rerank` allows changing the order between regular rankings, when
    /// the held one has become plainly wrong.
    fn rebuild(&mut self, mut rerank: bool, may_rerank: bool, now: Instant) {
        let needle = self.filter.to_lowercase();
        let shown = |p: &Proc| needle.is_empty() || self.matches_text(p, &needle);
        let procs = &self.view.procs;
        let mut rows = Vec::new();
        if self.flat {
            let alive = procs.iter().filter(|p| !p.exited && shown(p));
            rows.extend(alive.map(|p| proc_row(p, false)));
            self.arrange_top(&mut rows, &mut rerank, may_rerank);
        } else {
            let filtered = (!needle.is_empty()).then(|| group(procs, shown));
            let groups = filtered.as_ref().unwrap_or(&self.view.groups);
            let mut tops: Vec<Row> = groups
                .iter()
                .map(|g| group_row(g, procs, self.open.contains(&g.name)))
                .collect();
            self.arrange_top(&mut tops, &mut rerank, may_rerank);
            rows.reserve(tops.len());
            for top in tops {
                let members = top.open.then(|| groups.iter().find(|g| g.name == top.name));
                rows.push(top);
                if let Some(g) = members.flatten() {
                    let alive = g.members.iter().map(|&i| &procs[i as usize]);
                    let alive = alive.filter(|p| !p.exited);
                    let mut children: Vec<Row> = alive.map(|p| proc_row(p, true)).collect();
                    self.arrange(&mut children, rerank);
                    rows.extend(children);
                }
            }
        }
        if rerank {
            self.rank.clear();
            self.rank
                .extend(rows.iter().enumerate().map(|(i, r)| (r.key.clone(), i)));
            self.ranked_at = Some(now);
        }
        self.rows = rows;
        self.keep_selection_visible();
    }

    fn arrange_top(&self, rows: &mut [Row], rerank: &mut bool, may_rerank: bool) {
        self.arrange(rows, *rerank);
        if !*rerank && may_rerank && self.glaringly_out_of_order(rows) {
            *rerank = true;
            self.arrange(rows, true);
        }
    }

    fn glaringly_out_of_order(&self, rows: &[Row]) -> bool {
        let share = match self.sort {
            Sort::Cpu => |r: &Row| r.cpu,
            Sort::Gpu => |r: &Row| r.gpu,
            Sort::Memory | Sort::Disk => return false,
        };
        let mut above = f64::INFINITY;
        rows.iter().any(|r| {
            let share = share(r).unwrap_or(0.0);
            let wrong = share > above + GLARING.0 && share > above * GLARING.1;
            above = above.min(share);
            wrong
        })
    }

    fn arrange(&self, rows: &mut [Row], rerank: bool) {
        let mut newcomers = rows;
        if !rerank {
            // Those that have a place keep it; the others go to the end.
            let place = |r: &Row| self.rank.get(&r.key).copied().unwrap_or(usize::MAX);
            newcomers.sort_by_cached_key(place);
            let known = newcomers.partition_point(|r| self.rank.contains_key(&r.key));
            newcomers = &mut newcomers[known..];
        }
        newcomers.sort_unstable_by(|a, b| self.compare(a, b));
    }

    fn compare(&self, a: &Row, b: &Row) -> Ordering {
        let busy = |share: Option<f64>| share.filter(|s| *s >= IDLE).unwrap_or(0.0);
        let by_cpu = || busy(b.cpu).total_cmp(&busy(a.cpu));
        let by_memory = || b.memory.cmp(&a.memory);
        let first = match self.sort {
            Sort::Cpu => by_cpu(),
            Sort::Gpu => busy(b.gpu).total_cmp(&busy(a.gpu)).then_with(by_cpu),
            Sort::Memory => by_memory(),
            Sort::Disk => b
                .disk
                .unwrap_or(0.0)
                .total_cmp(&a.disk.unwrap_or(0.0))
                .then_with(by_cpu),
        };
        first
            .then_with(by_memory)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.pid.cmp(&b.pid))
    }

    fn refresh(&mut self) {
        self.rebuild(true, true, Instant::now());
    }

    // ── Selection ──

    fn keep_selection_visible(&mut self) {
        let last_page = self.rows.len().saturating_sub(self.page);
        if let Some(i) = self.selected_index() {
            self.scroll = self.scroll.clamp((i + 1).saturating_sub(self.page), i);
        }
        self.scroll = self.scroll.min(last_page);
    }

    /// Called by the draw pass once it knows how many rows fit.
    pub fn set_page(&mut self, page: usize) {
        self.page = page.max(1);
        self.keep_selection_visible();
    }

    /// Called by the draw pass once it knows how much of the help fits.
    pub fn set_help_end(&mut self, end: usize) {
        self.help_end = end;
        self.help_at = self.help_at.min(end);
    }

    fn select(&mut self, i: usize) {
        if let Some(row) = self.rows.get(i.min(self.rows.len().saturating_sub(1))) {
            self.selected = Some(row.key.clone());
            self.keep_selection_visible();
        }
    }

    fn step(&mut self, by: isize) {
        let next = match self.selected_index() {
            Some(i) => i.saturating_add_signed(by),
            None => self.scroll,
        };
        self.select(next);
    }

    fn selected_row(&self) -> Option<&Row> {
        self.selected_index().and_then(|i| self.rows.get(i))
    }

    /// The process behind the selection, or a group's busiest.
    pub fn selected_proc(&self) -> Option<&Proc> {
        match self.selected.as_ref()? {
            RowKey::Proc(k) => self.view.procs.iter().find(|p| p.key == *k),
            RowKey::Group(name) => self
                .view
                .procs
                .iter()
                // The same processes the row sums up, or the two would disagree.
                .filter(|p| !p.exited && p.identity.group == *name && self.matches(p))
                .max_by(|a, b| a.cpu.unwrap_or(0.0).total_cmp(&b.cpu.unwrap_or(0.0))),
        }
    }

    fn set_open(&mut self, open: Option<bool>) {
        let Some(row) = self.selected_row() else {
            return;
        };
        let (name, was_open) = match &row.key {
            RowKey::Group(name) if row.count > 1 || row.open => (name.clone(), row.open),
            // Closing from inside a group closes it and lands on its header.
            RowKey::Proc(_) if row.child && open != Some(true) => match self.selected_proc() {
                Some(p) => (p.identity.group.clone(), true),
                None => return,
            },
            _ => return,
        };
        if open.unwrap_or(!was_open) {
            self.open.insert(name);
        } else {
            self.open.remove(&name);
            self.selected = Some(RowKey::Group(name));
        }
        self.refresh();
    }

    fn ask_to_stop(&mut self) {
        let Some(row) = self.selected_row() else {
            self.say("select something first with ↑ ↓".into());
            return;
        };
        let me = std::process::id() as i32;
        let targets: Vec<&Proc> = self
            .view
            .procs
            .iter()
            .filter(|p| !p.exited && p.key.pid > 1 && p.key.pid != me)
            // A filtered group row stands for the processes that match.
            .filter(|p| match &row.key {
                RowKey::Proc(k) => p.key == *k,
                RowKey::Group(name) => p.identity.group == *name && self.matches(p),
            })
            .collect();
        if targets.is_empty() {
            self.say(format!("{} cannot be stopped from here", row.name));
        } else {
            let mut all = self.view.procs.iter();
            let my_name = all.find(|p| p.key.pid == me);
            let my_name = my_name.map_or("", |p| &*p.identity.user);
            self.confirm = Some(Confirm {
                name: row.name.clone(),
                mix: origin::mix(&targets, my_name),
                targets: targets.iter().map(|p| p.key).collect(),
                painted: false,
                seen: None,
            });
        }
    }

    // ── Keys ──

    /// `now` is when the key was read.
    pub fn key(&mut self, key: KeyEvent, now: Instant) -> Action {
        if always_quits(&key) {
            return Action::Quit;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('z') if ctrl => {
                if let Some(c) = &mut self.confirm {
                    c.seen = None; // the shell takes the screen
                }
                self.monitor.covered();
                return Action::Suspend;
            }
            _ if self.pane == Pane::Monitor => {
                let (view, host) = (&self.view, &self.host);
                let action = self.monitor.key(key, now, Seen { view, host });
                return self.follow(action);
            }
            _ if ctrl => return Action::None,
            _ => {}
        }
        // Alt-y is no more an answer than ctrl-y, and esc with y right after it looks the same.
        if self.confirm.is_some() && key.modifiers.intersects(!KeyModifiers::SHIFT) {
            return Action::None;
        }
        if let Some(confirm) = self.confirm.take() {
            let force = match key.code {
                KeyCode::Char('y') => false,
                KeyCode::Char('f') => true,
                _ => return Action::None,
            };
            let read = |t| now.saturating_duration_since(t) >= READ_FIRST;
            if !confirm.seen.is_some_and(read) {
                // It stays, so that nobody takes it for answered.
                self.confirm = Some(confirm);
                let key = if force { 'f' } else { 'y' };
                self.say(format!("not stopped: {key} came too soon to count"));
                return Action::None;
            }
            return Action::Signal {
                name: confirm.name,
                targets: confirm.targets,
                force,
            };
        }
        if self.help {
            // Any key closes it, but not the ones that reach the rest of it.
            let by = match key.code {
                _ if self.help_end == 0 => 0,
                KeyCode::Down | KeyCode::Char('j') => 1,
                KeyCode::Up | KeyCode::Char('k') => -1,
                KeyCode::PageDown => 8,
                KeyCode::PageUp => -8,
                _ => 0,
            };
            self.help = by != 0;
            self.help_at = self.help_at.saturating_add_signed(by).min(self.help_end);
            return Action::None;
        }
        if self.typing {
            match key.code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.filter.clear();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                }
                KeyCode::Char(c) => self.filter.push(c),
                _ => return Action::None,
            }
            self.refresh();
            return Action::None;
        }

        // The same in both panes.
        match key.code {
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('t') => {
                self.go_to(match self.pane {
                    Pane::Heat => Pane::Usage,
                    _ => Pane::Heat,
                });
                return Action::None;
            }
            KeyCode::Tab => {
                self.go_to(match self.pane {
                    Pane::Usage => Pane::Heat,
                    _ => Pane::Monitor,
                });
                return Action::None;
            }
            KeyCode::Char(' ') => {
                self.paused = !self.paused;
                return Action::None;
            }
            KeyCode::Char('?') => {
                self.help = true;
                self.help_at = 0;
                return Action::None;
            }
            KeyCode::Char(c @ ('+' | '=' | '-')) => {
                self.change_interval(c == '-');
                return Action::None;
            }
            _ => {}
        }
        if self.pane == Pane::Heat {
            return self.heat_key(key.code);
        }

        let page = self.page as isize;
        match key.code {
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::PageDown => self.step(page),
            KeyCode::PageUp => self.step(-page),
            KeyCode::Home => self.select(0),
            KeyCode::End => self.select(usize::MAX),
            KeyCode::Enter => self.set_open(None),
            KeyCode::Right | KeyCode::Char('l') => self.set_open(Some(true)),
            KeyCode::Left | KeyCode::Char('h') => self.set_open(Some(false)),
            KeyCode::Char('c') => self.sort_by(Sort::Cpu),
            KeyCode::Char('g') if self.host.tells_gpu_use => self.sort_by(Sort::Gpu),
            KeyCode::Char('g') => self.say("this system does not say who uses the GPU".into()),
            KeyCode::Char('m') => self.sort_by(Sort::Memory),
            KeyCode::Char('d') => self.sort_by(Sort::Disk),
            KeyCode::Char('a') => {
                self.flat = !self.flat;
                self.selected = None;
                self.scroll = 0;
                self.refresh();
            }
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Char('x') => self.ask_to_stop(),
            KeyCode::Esc => {
                // One layer at a time: selection first, then the filter.
                if self.selected.take().is_none() {
                    self.filter.clear();
                }
                self.scroll = 0;
                self.refresh();
            }
            _ => return Action::None,
        }
        self.key_at = Some(now);
        Action::None
    }

    /// The monitor can only ask for another pane to be shown.
    fn follow(&mut self, action: Action) -> Action {
        match action {
            Action::Show(pane) => {
                self.go_to(pane);
                Action::None
            }
            action => action,
        }
    }

    /// Nothing if nothing comes of it. `now` is when it was read.
    pub fn mouse(&mut self, mouse: MouseEvent, now: Instant) -> Option<Action> {
        if self.pane != Pane::Monitor {
            return None;
        }
        let (view, host) = (&self.view, &self.host);
        let action = self.monitor.mouse(mouse, now, Seen { view, host })?;
        Some(self.follow(action))
    }

    /// Text is for the filter while that is being typed, and means nothing elsewhere.
    /// A line break in it is dropped like any control character: it is not the enter
    /// key, or the rest of the text would be taken for commands.
    pub fn paste(&mut self, text: &str) {
        if self.pane == Pane::Monitor {
            self.monitor.paste(&clean(text));
        } else if self.typing {
            let room = FILTER_HOLDS.saturating_sub(self.filter.chars().count());
            self.filter.extend(clean(text).chars().take(room));
            self.refresh();
        }
    }

    fn heat_key(&mut self, code: KeyCode) -> Action {
        let (list, heat) = (&mut self.heat, &*self.view.heat);
        let page = list.page as isize;
        match code {
            KeyCode::Down | KeyCode::Char('j') => list.step(1, heat),
            KeyCode::Up | KeyCode::Char('k') => list.step(-1, heat),
            KeyCode::PageDown => list.step(page, heat),
            KeyCode::PageUp => list.step(-page, heat),
            KeyCode::Home => list.selected = list.rows(heat).first().cloned(),
            KeyCode::End => list.selected = list.rows(heat).last().cloned(),
            KeyCode::Enter => list.set_open(None, heat),
            KeyCode::Right | KeyCode::Char('l') => list.set_open(Some(true), heat),
            KeyCode::Left | KeyCode::Char('h') => list.set_open(Some(false), heat),
            KeyCode::Char('r') => return Action::ForgetExtremes,
            // One layer at a time, as in the other pane.
            KeyCode::Esc if list.selected.take().is_none() => self.go_to(Pane::Usage),
            _ => {}
        }
        Action::None
    }

    fn sort_by(&mut self, sort: Sort) {
        self.sort = sort;
        self.selected = None;
        self.scroll = 0;
        self.refresh();
    }

    fn change_interval(&mut self, slower: bool) {
        let next = if slower {
            INTERVALS_MS.iter().find(|&&ms| ms > self.interval_ms)
        } else {
            INTERVALS_MS.iter().rev().find(|&&ms| ms < self.interval_ms)
        };
        self.interval_ms = next.copied().unwrap_or(self.interval_ms);
    }
}

fn proc_row(p: &Proc, child: bool) -> Row {
    Row {
        key: RowKey::Proc(p.key),
        name: p.identity.name.clone(),
        count: 1,
        child,
        open: false,
        mixed: false,
        cpu: p.cpu,
        estimated: p.estimated,
        gpu: p.gpu,
        memory: p.memory,
        memory_estimated: p.memory_estimated,
        disk: p.disk,
        partial: PerFigure::default(),
        pid: (!p.estimated).then_some(p.key.pid),
        user: p.identity.user.clone(),
        users: 1,
        detail: detail(p),
    }
}

fn detail(p: &Proc) -> Detail {
    if p.key.pid == 0 {
        Detail::Fixed("macOS itself")
    } else {
        Detail::Text(p.identity.detail.clone())
    }
}

fn group_row(g: &Group, procs: &[Proc], open: bool) -> Row {
    let count = g.alive;
    let mut members = g.members.iter().map(|&i| &procs[i as usize]);
    let estimated = members.clone().any(|p| p.estimated);
    let alive = members.clone().filter(|p| !p.exited);
    let users = origin::users(alive.clone());
    let mixed = origin::is_mixed(alive);
    let busiest = members.find(|p| !p.exited);
    let single = busiest.filter(|_| count == 1);
    let detail = match (single, busiest) {
        (Some(p), _) => detail(p),
        (None, None) => Detail::Fixed("just exited"),
        // Which of the forty helpers is it?
        (None, Some(p)) if p.cpu.unwrap_or(0.0) >= IDLE => {
            let id = &p.identity;
            let what = if id.name == g.name {
                &id.detail
            } else {
                &id.name
            };
            Detail::Mostly(p.key.pid, what.clone())
        }
        (None, Some(_)) => Detail::Fixed(""),
    };
    Row {
        key: RowKey::Group(g.name.clone()),
        name: g.name.clone(),
        count,
        child: false,
        open: open && count > 0,
        mixed,
        cpu: g.cpu,
        estimated,
        gpu: g.gpu,
        memory: g.memory,
        memory_estimated: g.memory_estimated,
        disk: g.disk,
        partial: g.partial,
        pid: single.filter(|p| !p.estimated).map(|p| p.key.pid),
        user: busiest.map_or_else(Arc::default, |p| p.identity.user.clone()),
        users,
        detail,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::origin::tests::at;
    use crate::sys::Cluster;
    use std::sync::Arc;
    use std::time::SystemTime;

    pub fn host() -> Host {
        Host {
            chip: "Apple M5 Pro".into(),
            clusters: vec![
                Cluster {
                    name: "Super".into(),
                    cores: (12..18).collect(),
                },
                Cluster {
                    name: "Performance".into(),
                    cores: (0..12).collect(),
                },
            ],
            core_ids: Vec::new(),
            boot: SystemTime::now() - Duration::from_secs(1_900_000),
            is_root: false,
            sees_everything: true,
            tells_gpu_use: true,
        }
    }

    pub fn proc(pid: i32, group: &str, cpu: f64, memory_mb: u64) -> Proc {
        Proc {
            key: ProcKey { pid, start_us: 1 },
            identity: Arc::new(Identity {
                group: group.into(),
                name: format!("{group} helper").into(),
                user: "me".into(),
                ..Identity::default()
            }),
            cpu: Some(cpu),
            estimated: false,
            gpu: Some(0.0),
            memory: Some(memory_mb << 20),
            memory_estimated: false,
            disk: Some(0.0),
            withheld: PerFigure::default(),
            exited: false,
            facts: crate::sys::Facts::default(),
            cpu_ns: None,
        }
    }

    fn app(procs: Vec<Proc>) -> App {
        let mut a = App::new(host(), 250);
        a.page = 10;
        a.update(View::of(procs), Instant::now());
        a
    }

    fn press(a: &mut App, code: KeyCode) -> Action {
        press_at(a, code, Instant::now())
    }

    fn press_at(a: &mut App, code: KeyCode, now: Instant) -> Action {
        a.key(KeyEvent::new(code, KeyModifiers::NONE), now)
    }

    /// Puts what there is to see on a screen of this size.
    fn show(a: &mut App, (w, h): (u16, u16), now: Instant) {
        crate::ui::tests::screen(a, w, h);
        a.drawn(now);
    }

    fn names(a: &App) -> Vec<&str> {
        a.rows.iter().map(|r| &*r.name).collect()
    }

    #[test]
    fn apps_are_summed_and_idle_ones_ranked_by_memory() {
        let a = app(vec![
            proc(1, "Idle small", 0.004, 10),
            proc(2, "Chrome", 0.3, 100),
            proc(3, "Chrome", 0.4, 100),
            proc(4, "rustc", 0.5, 50),
            proc(5, "Idle big", 0.001, 900),
        ]);
        assert_eq!(names(&a), ["Chrome", "rustc", "Idle big", "Idle small"]);
        assert_eq!((a.rows[0].count, a.rows[0].pid), (2, None));
        assert!((a.rows[0].cpu.unwrap() - 0.7).abs() < 1e-9);
    }

    #[test]
    fn rows_hold_their_place_between_rankings_while_values_move() {
        let mut a = app(vec![proc(1, "a", 0.9, 1), proc(2, "b", 0.1, 1)]);
        let t = a.ranked_at.unwrap();
        let swapped = || View::of(vec![proc(1, "a", 0.80, 1), proc(2, "b", 0.84, 1)]);
        a.update(swapped(), t + Duration::from_millis(250));
        assert_eq!(names(&a), ["a", "b"]);
        assert_eq!(a.rows[0].cpu, Some(0.80));
        a.update(swapped(), t + Duration::from_secs(1));
        assert_eq!(names(&a), ["b", "a"]);
    }

    #[test]
    fn a_big_change_reorders_at_once_unless_the_user_is_choosing() {
        let start = || app(vec![proc(1, "a", 0.9, 1), proc(2, "b", 0.1, 1)]);
        let flipped = || View::of(vec![proc(1, "a", 0.1, 1), proc(2, "b", 0.9, 1)]);
        let mut a = start();
        let soon = a.ranked_at.unwrap() + Duration::from_millis(250);
        a.update(flipped(), soon);
        assert_eq!(names(&a), ["b", "a"]);

        let mut a = start();
        press(&mut a, KeyCode::Down);
        a.update(flipped(), soon);
        assert_eq!(names(&a), ["a", "b"]);
    }

    #[test]
    fn stopping_a_group_asks_first_and_targets_only_what_matches() {
        let mut a = app(vec![
            proc(10, "x", 0.5, 1),
            proc(11, "x", 0.4, 1),
            proc(12, "y", 0.1, 1),
        ]);
        press(&mut a, KeyCode::Down);
        assert_eq!(press(&mut a, KeyCode::Char('x')), Action::None);
        assert_eq!(a.confirm.as_ref().unwrap().targets.len(), 2);
        assert_eq!(press(&mut a, KeyCode::Enter), Action::None); // anything else cancels
        assert!(a.confirm.is_none());

        a.filter = "11".into();
        a.refresh();
        press(&mut a, KeyCode::Char('x'));
        assert_eq!(a.selected_proc().unwrap().key.pid, 11);
        assert_eq!(press(&mut a, KeyCode::Char('n')), Action::None);
        assert!(a.confirm.is_none());
        let t = ask(&mut a);
        let y = press_at(&mut a, KeyCode::Char('y'), t);
        let Action::Signal { targets, force, .. } = y else {
            panic!()
        };
        assert_eq!((targets[0].pid, targets.len(), force), (11, 1, false));
        assert!(a.confirm.is_none());
    }

    /// Asks to stop the selection. Returns when that can be answered.
    fn ask(a: &mut App) -> Instant {
        let t = Instant::now();
        press_at(a, KeyCode::Char('x'), t);
        show(a, (80, 24), t);
        t + READ_FIRST
    }

    /// Who is stopped if the question is answered with yes, by pid and start.
    fn stopped(a: &mut App) -> Vec<(i32, u64)> {
        let t = ask(a);
        let Action::Signal { targets, .. } = press_at(a, KeyCode::Char('y'), t) else {
            return Vec::new();
        };
        let mut who: Vec<_> = targets.iter().map(|k| (k.pid, k.start_us)).collect();
        who.sort_unstable();
        who
    }

    #[test]
    fn the_row_of_a_process_stops_that_one_alone() {
        let mut again = proc(11, "x", 0.2, 1);
        again.key.start_us = 2; // the same pid at another time is somebody else
        let procs = vec![
            proc(10, "x", 0.5, 1),
            proc(11, "x", 0.4, 1),
            again,
            proc(12, "y", 0.1, 1),
        ];
        // In its opened app, and in the list of all processes.
        for (keys, rows) in [("jl", 1..4), ("a", 0..4)] {
            let mut a = app(procs.clone());
            for c in keys.chars() {
                press(&mut a, KeyCode::Char(c));
            }
            for i in rows {
                a.select(i);
                let Some(RowKey::Proc(k)) = a.selected.clone() else {
                    panic!("row {i} is not a process")
                };
                assert_eq!(stopped(&mut a), [(k.pid, k.start_us)]);
            }
        }
    }

    #[test]
    fn the_row_of_an_app_stops_those_it_stands_for_and_nobody_else() {
        let mut exited = at(11, "me", "/a");
        exited.exited = true;
        let procs = vec![
            at(1, "me", "/a"),
            at(10, "me", "/a"),
            exited,
            at(12, "Root", "/a"),
            at(13, "me", "/a"),
            at(std::process::id() as i32, "me", "/a"),
            proc(14, "other", 0.0, 0),
        ];
        let who = |filter: &str| {
            let mut a = app(procs.clone());
            a.filter = filter.into();
            a.refresh();
            a.selected = Some(RowKey::Group("app".into()));
            stopped(&mut a)
        };
        assert_eq!(who(""), [(10, 1), (12, 1), (13, 1)]);
        assert_eq!(who("me"), [(10, 1), (13, 1)]);
        assert_eq!(who("Root"), [(12, 1)]);
        // Capitals make no difference, here as in what is shown.
        assert_eq!(who("ME"), [(10, 1), (13, 1)]);
        assert_eq!(who("root"), [(12, 1)]);
    }

    #[test]
    fn who_is_stopped_is_settled_by_the_question() {
        let mut a = app(vec![proc(10, "x", 0.5, 1), proc(11, "x", 0.4, 1)]);
        press(&mut a, KeyCode::Down);
        let t = ask(&mut a);
        // One exits, somebody else gets the pid of the other, and one more joins them.
        let mut other = proc(11, "x", 0.4, 1);
        other.key.start_us = 2;
        a.update(View::of(vec![other, proc(12, "x", 0.9, 1)]), t);
        let Action::Signal { name, targets, .. } = press_at(&mut a, KeyCode::Char('y'), t) else {
            panic!()
        };
        // The one with the new pid is told apart by its start: see `sys::signal`.
        let asked = [10, 11].map(|pid| ProcKey { pid, start_us: 1 });
        assert_eq!((&*name, targets), ("x", asked.to_vec()));
    }

    #[test]
    fn only_y_and_f_are_answers_and_any_other_key_does_nothing_but_cancel() {
        use KeyCode::*;
        let state = |a: &App| {
            let modes = (a.pane, a.sort, a.flat, a.typing, a.paused, a.help);
            (modes, a.selected.clone(), a.filter.clone(), a.rows.len())
        };
        let question = || {
            let mut a = app(vec![proc(10, "x", 0.5, 1), proc(11, "x", 0.4, 1)]);
            press(&mut a, Down);
            let t = ask(&mut a);
            assert!(a.confirm.is_some());
            (a, t)
        };
        let others = [
            Enter,
            Esc,
            Backspace,
            Delete,
            Insert,
            Tab,
            BackTab,
            Up,
            Down,
            Left,
            Right,
            Home,
            End,
            PageUp,
            PageDown,
            F(1),
            Char('ÿ'),
        ];
        let typed = (' '..='~')
            .map(Char)
            .filter(|k| ![Char('y'), Char('f')].contains(k));
        for key in typed.chain(others) {
            // Capitals come with shift.
            for with in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
                let (mut a, t) = question();
                let before = state(&a);
                assert_eq!(a.key(KeyEvent::new(key, with), t), Action::None, "{key:?}");
                assert!(a.confirm.is_none(), "{key:?}");
                assert!(state(&a) == before, "{key:?}");
                assert_eq!(press_at(&mut a, Char('y'), t), Action::None, "{key:?}");
            }
        }
        for (key, forced) in [('y', false), ('f', true)] {
            let (mut a, t) = question();
            let action = press_at(&mut a, Char(key), t);
            assert!(matches!(action, Action::Signal { force, .. } if force == forced));
            // Once.
            assert!(a.confirm.is_none());
            assert_eq!(press_at(&mut a, Char(key), t), Action::None);
        }
    }

    #[test]
    fn the_question_names_what_is_stopped_and_nobody_else() {
        let all = vec![
            at(10, "me", "/a/app"),
            at(11, "me", "/b/app"),
            at(12, "root", "/c/app"),
        ];
        let ask = |filter: &str| {
            let mut a = app(all.clone());
            a.filter = filter.into();
            a.refresh();
            press(&mut a, KeyCode::Down);
            let row = (a.rows[0].mixed, a.rows[0].users);
            press(&mut a, KeyCode::Char('x'));
            // What comes after the key changes nothing about the question.
            a.update(View::of(vec![at(13, "eve", "/d/app")]), Instant::now());
            let c = a.confirm.unwrap();
            let mix = c.mix.map(|m| (m.users, m.places, m.origins.len()));
            (row, c.targets.len(), mix)
        };
        assert_eq!(ask(""), ((true, 2), 3, Some((2, 3, 3))));
        // The filter leaves two of one user, or one alone.
        assert_eq!(ask("me"), ((true, 1), 2, Some((1, 2, 2))));
        assert_eq!(ask("root"), ((false, 1), 1, None));
    }

    #[test]
    fn ones_own_are_named_first() {
        let myself = std::process::id() as i32;
        let mut a = app(vec![
            at(10, "adam", "/a"),
            at(11, "adam", "/a"),
            at(12, "zoe", "/a"),
            Proc {
                key: ProcKey {
                    pid: myself,
                    start_us: 1,
                },
                ..at(0, "zoe", "/a")
            },
        ]);
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Char('x'));
        let c = a.confirm.unwrap();
        assert_eq!(c.targets.len(), 3); // not wut itself
        assert_eq!(&*c.mix.unwrap().origins[0].user, "zoe");
    }

    #[test]
    fn a_process_that_has_exited_mixes_nothing() {
        let look = |exited| {
            let mut procs = vec![
                at(10, "me", "/a/app"),
                at(11, "me", "/a/app"),
                at(12, "root", "/b/app"),
            ];
            procs[2].exited = exited;
            let row = app(procs).rows.remove(0);
            (row.mixed, row.users)
        };
        assert_eq!(look(false), (true, 2));
        assert_eq!(look(true), (false, 1));
    }

    #[test]
    fn a_question_takes_an_answer_once_it_could_be_read() {
        let ms = Duration::from_millis;
        let (screen, tiny) = ((80, 24), (20, 5));
        let t = Instant::now();
        let ask = || {
            let mut a = app(vec![proc(10, "x", 0.5, 1)]);
            press_at(&mut a, KeyCode::Down, t);
            press_at(&mut a, KeyCode::Char('x'), t);
            a
        };
        // Whether it is answered; if not, it is still there.
        let answer = |a: &mut App, key, now| {
            let action = press_at(a, KeyCode::Char(key), now);
            let answered = matches!(action, Action::Signal { force, .. } if force == (key == 'f'));
            assert_eq!(a.confirm.is_none(), answered);
            answered
        };

        // Time counts from the first frame it is in, not from the key that asked.
        for key in ['y', 'f'] {
            let mut a = ask();
            let drawn = t + ms(3000);
            assert!(!answer(&mut a, key, drawn));
            show(&mut a, screen, drawn);
            assert!(!answer(&mut a, key, t)); // read before that, handled after it
            assert!(!answer(&mut a, key, drawn + ms(1)));
            show(&mut a, screen, drawn + ms(250));
            // Half a second, as the help and the README say.
            assert!(!answer(&mut a, key, drawn + ms(499)));
            assert!(answer(&mut a, key, drawn + ms(500)));
        }

        // Another question starts over.
        let mut a = ask();
        show(&mut a, screen, t);
        press_at(&mut a, KeyCode::Char('n'), t + ms(3000));
        press_at(&mut a, KeyCode::Char('x'), t + ms(3000));
        assert!(!answer(&mut a, 'y', t + ms(3000)));

        // So does one that went off the screen: too small, or left to the shell.
        let mut a = ask();
        show(&mut a, screen, t);
        show(&mut a, tiny, t + ms(3000));
        assert!(!answer(&mut a, 'y', t + ms(4000)));
        show(&mut a, screen, t + ms(4000));
        assert!(!answer(&mut a, 'y', t + ms(4001)));
        let ctrl_z = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL);
        assert_eq!(a.key(ctrl_z, t + ms(5000)), Action::Suspend);
        assert!(!answer(&mut a, 'y', t + ms(6000)));
        show(&mut a, screen, t + ms(6000));
        assert!(answer(&mut a, 'y', t + ms(6000) + READ_FIRST));
    }

    #[test]
    fn a_key_with_a_modifier_is_no_answer() {
        let mut a = app(vec![proc(10, "x", 0.5, 1)]);
        let t = Instant::now();
        press_at(&mut a, KeyCode::Down, t);
        press_at(&mut a, KeyCode::Char('x'), t);
        show(&mut a, (80, 24), t);
        let later = t + Duration::from_secs(3);
        for with in [
            KeyModifiers::ALT,
            KeyModifiers::ALT | KeyModifiers::SHIFT,
            KeyModifiers::CONTROL,
            KeyModifiers::SUPER,
        ] {
            for key in ['y', 'f', 'n'] {
                let key = KeyEvent::new(KeyCode::Char(key), with);
                assert_eq!(a.key(key, later), Action::None, "{key:?}");
                assert!(a.confirm.is_some(), "{key:?}");
            }
        }
        let y = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::SHIFT);
        assert!(matches!(a.key(y, later), Action::Signal { .. }));
    }

    #[test]
    fn text_that_arrives_at_once_answers_no_question() {
        for text in ["jxy", "jxf", "just use the proxy", "k: oxford", "jxyyffyf"] {
            let mut a = app(vec![proc(10, "x", 0.5, 1), proc(11, "y", 0.4, 1)]);
            for c in text.chars() {
                let action = press(&mut a, KeyCode::Char(c));
                assert!(!matches!(action, Action::Signal { .. }), "{text:?}");
            }
        }
    }

    #[test]
    fn groups_open_and_close_from_inside() {
        let mut a = app(vec![proc(10, "x", 0.5, 1), proc(11, "x", 0.4, 1)]);
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Enter);
        assert_eq!(a.rows.len(), 3);
        press(&mut a, KeyCode::Down);
        assert_eq!(a.selected_row().unwrap().pid, Some(10));
        press(&mut a, KeyCode::Left);
        assert_eq!((a.rows.len(), a.selected_index()), (1, Some(0)));
    }

    #[test]
    fn the_temperature_pane_opens_parts_and_leaves_the_other_pane_alone() {
        use crate::heat::{tests::part, Memory};
        use crate::sys::{Kind, Sensors};
        let mut a = app(vec![proc(10, "x", 0.5, 1)]);
        press(&mut a, KeyCode::Down);
        let kept = a.selected.clone();
        let drive = part(Kind::Drive, "SSD", None, &[("only", 30.0)]);
        let cpu = part(Kind::Cpu, "CPU", None, &[("one", 50.0), ("two", 40.0)]);
        a.view.heat = Arc::new(Memory::default().take(
            Sensors {
                parts: vec![cpu, drive],
                ..Sensors::default()
            },
            Instant::now(),
        ));
        press(&mut a, KeyCode::Char('t'));
        assert_eq!(a.pane, Pane::Heat);
        a.heat.set_page(10, &a.view.heat);
        let rows = |a: &App| a.heat.rows(&a.view.heat).len();
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Enter);
        assert_eq!(rows(&a), 4);
        press(&mut a, KeyCode::Down);
        assert_eq!(a.heat.selected.as_ref().unwrap().1.as_deref(), Some("one"));
        press(&mut a, KeyCode::Left);
        assert_eq!((rows(&a), &a.heat.selected.as_ref().unwrap().1), (2, &None));
        press(&mut a, KeyCode::End);
        press(&mut a, KeyCode::Enter); // a single sensor has nothing to open
        assert_eq!(rows(&a), 2);
        // Nothing here can stop a process or change the list of them.
        assert_eq!(press(&mut a, KeyCode::Char('x')), Action::None);
        assert!(a.confirm.is_none());
        press(&mut a, KeyCode::Esc);
        press(&mut a, KeyCode::Esc);
        assert_eq!((a.pane, a.selected), (Pane::Usage, kept));
    }

    #[test]
    fn typing_a_filter_types_and_does_nothing_else() {
        let mut a = app(vec![proc(1, "xterm", 0.5, 1), proc(2, "bash", 0.4, 9)]);
        press(&mut a, KeyCode::Down);
        press(&mut a, KeyCode::Char('/'));
        for c in "Xqt".chars() {
            assert_eq!(press(&mut a, KeyCode::Char(c)), Action::None);
        }
        assert_eq!((a.rows.len(), a.confirm.is_none()), (0, true));
        press(&mut a, KeyCode::Down); // means nothing here
        press(&mut a, KeyCode::Backspace);
        press(&mut a, KeyCode::Backspace);
        assert_eq!(names(&a), ["xterm"]);
        press(&mut a, KeyCode::Enter);
        assert_eq!((a.typing, a.filter.as_str()), (false, "X"));
        // One layer at a time.
        press(&mut a, KeyCode::Esc);
        assert_eq!((a.selected.is_none(), a.rows.len()), (true, 1));
        press(&mut a, KeyCode::Esc);
        assert_eq!(names(&a), ["xterm", "bash"]);
        press(&mut a, KeyCode::Char('/'));
        press(&mut a, KeyCode::Char('2')); // a whole pid
        assert_eq!(names(&a), ["bash"]);
        press(&mut a, KeyCode::Esc);
        assert_eq!((a.typing, a.rows.len()), (false, 2));
    }

    #[test]
    fn pasted_text_goes_into_the_filter_and_nowhere_else() {
        let mut a = app(vec![proc(3, "xterm", 0.5, 1), proc(4, "bash", 0.4, 9)]);
        press(&mut a, KeyCode::Down);
        a.paste("/jxyq");
        assert_eq!((a.typing, a.confirm.is_none()), (false, true));
        press(&mut a, KeyCode::Char('x'));
        a.paste("n"); // is not an answer either
        assert!(a.confirm.is_some());
        press(&mut a, KeyCode::Esc);

        press(&mut a, KeyCode::Char('/'));
        press(&mut a, KeyCode::Char('x'));
        a.paste("te\x1b\u{202e}r\r\nm\n");
        assert_eq!((a.typing, a.filter.as_str()), (true, "xterm"));
        assert_eq!(names(&a), ["xterm"]);
    }

    #[test]
    fn a_large_paste_does_not_hold_everything_up() {
        let mut a = app(vec![proc(3, "xterm", 0.5, 1)]);
        press(&mut a, KeyCode::Char('/'));
        press(&mut a, KeyCode::Char('x'));
        let start = Instant::now();
        for _ in 0..2 {
            a.paste(&"é".repeat(1 << 20));
            assert_eq!(a.filter.chars().count(), 300);
            show(&mut a, (80, 24), start); // what took minutes was drawing it
        }
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(a.filter, format!("x{}", "é".repeat(299)));
    }

    #[test]
    fn ranking_by_memory_and_disk_and_one_row_per_process() {
        let mut procs = vec![
            proc(1, "cpu", 0.9, 1),
            proc(2, "memory", 0.1, 900),
            proc(3, "disk", 0.2, 5),
            proc(4, "disk", 0.3, 5),
        ];
        procs[2].disk = Some(5e6);
        let mut a = app(procs);
        assert_eq!(names(&a), ["cpu", "disk", "memory"]);
        press(&mut a, KeyCode::Char('m'));
        assert_eq!(names(&a), ["memory", "disk", "cpu"]);
        press(&mut a, KeyCode::Char('d'));
        assert_eq!(names(&a), ["disk", "cpu", "memory"]);
        press(&mut a, KeyCode::Char('a'));
        let pids = |a: &App| a.rows.iter().map(|r| r.pid.unwrap()).collect::<Vec<_>>();
        assert_eq!(pids(&a), [3, 1, 4, 2]);
        press(&mut a, KeyCode::End);
        assert_eq!(a.selected_index(), Some(3));
        press(&mut a, KeyCode::Char('c'));
        assert_eq!((pids(&a), a.selected.is_none()), (vec![1, 4, 3, 2], true));
    }

    #[test]
    fn ranking_by_gpu_where_the_system_says_who_uses_it() {
        let mut procs = vec![
            proc(1, "cpu", 0.9, 1),
            proc(2, "game", 0.1, 9),
            proc(3, "browser", 0.2, 5),
            proc(4, "browser", 0.3, 5),
        ];
        for (p, gpu) in procs
            .iter_mut()
            .zip([None, Some(0.5), Some(0.2), Some(0.4)])
        {
            p.gpu = gpu;
        }
        let mut a = app(procs.clone());
        assert_eq!(names(&a), ["cpu", "browser", "game"]);
        press(&mut a, KeyCode::Char('g'));
        assert_eq!(names(&a), ["browser", "game", "cpu"]);
        assert!((a.rows[0].gpu.unwrap() - 0.6).abs() < 1e-9);
        assert_eq!(a.rows[2].gpu, None);
        // A plainly wrong order is put right at once, as for the CPU.
        let soon = a.ranked_at.unwrap() + Duration::from_millis(250);
        procs[1].gpu = Some(0.9);
        a.update(View::of(procs), soon);
        assert_eq!(names(&a), ["game", "browser", "cpu"]);

        a.host.tells_gpu_use = false;
        press(&mut a, KeyCode::Char('c'));
        press(&mut a, KeyCode::Char('g'));
        assert_eq!(a.sort, Sort::Cpu);
        assert!(a.notice(Instant::now()).is_some());
    }

    #[test]
    fn the_pace_has_a_fastest_and_a_slowest_step() {
        let mut a = app(vec![]);
        let pressed = |a: &mut App, c| {
            press(a, KeyCode::Char(c));
            a.interval_ms
        };
        let faster = |a: &mut App| pressed(a, '+');
        assert_eq!(faster(&mut a), 200);
        assert_eq!(faster(&mut a), 100);
        assert_eq!(faster(&mut a), 100);
        a.interval_ms = 1500; // from the command line
        assert_eq!(pressed(&mut a, '-'), 2000);
        assert_eq!(pressed(&mut a, '-'), 2000);
        a.interval_ms = 1500;
        assert_eq!(faster(&mut a), 1000);
    }

    #[test]
    fn a_paused_screen_stands_still_and_help_takes_one_key() {
        let mut a = app(vec![proc(1, "a", 0.9, 1)]);
        press(&mut a, KeyCode::Char(' '));
        a.update(View::default(), Instant::now());
        assert_eq!(a.rows.len(), 1);
        press(&mut a, KeyCode::Char(' '));
        a.update(View::default(), Instant::now());
        assert_eq!(a.rows.len(), 0);
        press(&mut a, KeyCode::Char('?'));
        assert_eq!(press(&mut a, KeyCode::Char('q')), Action::None);
        assert_eq!(
            (a.help, press(&mut a, KeyCode::Char('q'))),
            (false, Action::Quit)
        );
        let ctrl = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        assert_eq!(a.key(ctrl('c'), Instant::now()), Action::Quit);
        assert_eq!(a.key(ctrl('z'), Instant::now()), Action::Suspend);
        assert_eq!(a.key(ctrl('x'), Instant::now()), Action::None);
    }

    #[test]
    fn a_long_list_scrolls_only_as_far_as_it_must() {
        let mut a = app((1..=30)
            .map(|i| proc(i, &format!("p{i:02}"), 0.5, 1))
            .collect());
        press(&mut a, KeyCode::PageDown); // the first press selects
        assert_eq!((a.selected_index(), a.scroll), (Some(0), 0));
        press(&mut a, KeyCode::PageDown);
        assert_eq!((a.selected_index(), a.scroll), (Some(10), 1));
        press(&mut a, KeyCode::End);
        assert_eq!((a.selected_index(), a.scroll), (Some(29), 20));
        press(&mut a, KeyCode::PageUp);
        assert_eq!((a.selected_index(), a.scroll), (Some(19), 19));
        press(&mut a, KeyCode::Home);
        assert_eq!((a.selected_index(), a.scroll), (Some(0), 0));
        a.set_page(100);
        assert_eq!(a.scroll, 0);
        // The selected one exits: nothing else is selected in its place.
        a.update(View::of(vec![proc(2, "p02", 0.5, 1)]), Instant::now());
        assert!(a.selected.is_some() && a.selected_proc().is_none());
        press(&mut a, KeyCode::Char('x'));
        assert!(a.confirm.is_none());
    }

    #[test]
    fn the_system_and_wut_itself_cannot_be_targeted() {
        // -1 has what nobody is known to have used.
        for pid in [0, 1, -1, std::process::id() as i32] {
            for keys in ["j", "aj"] {
                let mut a = app(vec![proc(pid, "it", 0.5, 1)]);
                for c in keys.chars() {
                    press(&mut a, KeyCode::Char(c));
                }
                assert!(a.selected.is_some());
                press(&mut a, KeyCode::Char('x'));
                assert!(a.confirm.is_none(), "{pid}");
                let said = a.notice(Instant::now()).unwrap();
                assert!(said.ends_with("cannot be stopped from here"), "{said}");
            }
        }
    }

    #[test]
    fn nobody_is_stopped_before_somebody_is_selected() {
        let mut a = app(vec![proc(10, "x", 0.5, 1)]);
        assert_eq!(stopped(&mut a), []);
        assert!(a.notice(Instant::now()).unwrap().contains("select"));
    }
}
