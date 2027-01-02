//! The processes: their order, as a list or as a tree, and which of them is selected.

use std::cmp::Ordering;
use std::sync::Arc;

use super::past::Past;
use crate::fast::{Map, Set};
use crate::identity::Identity;
use crate::model::{Proc, View};
use crate::settings::{By, Settings};
use crate::sys::{self, Facts, Flow, Pattern, ProcKey};

/// Values in the small graph of a process: two to each of five characters.
const SPARK: usize = 10;
/// Using more than this, in percent, puts a process before those that used more in
/// their time. If one of the first few uses more than `VERY_BUSY`, it takes more than that.
const BUSY: f64 = 10.0;
const VERY_BUSY: f64 = 30.0;
/// At most this many.
const BUSY_ONES: usize = 10;
/// Kernel threads are all started by this one, on Linux.
const KTHREADD: i32 = 2;
/// Lines that the box about one process takes.
pub const DETAIL: u16 = 8;

/// What a process uses, or one with all that it has started.
#[derive(Clone, Copy, Default, Debug)]
pub struct Figures {
    /// In percent: of one core, or of them all. See `Settings::per_core`.
    pub cpu: Option<f64>,
    /// The same as an average over all the time it has been there.
    pub cpu_in_its_time: f64,
    pub memory: Option<u64>,
    pub threads: Option<u32>,
}

impl Figures {
    fn add(&mut self, other: &Figures) {
        fn sum<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        }
        self.cpu = sum(self.cpu, other.cpu);
        self.cpu_in_its_time += other.cpu_in_its_time;
        self.memory = sum(self.memory, other.memory);
        self.threads = sum(self.threads, other.threads);
    }
}

#[derive(Clone)]
pub struct Item {
    pub key: ProcKey,
    pub identity: Arc<Identity>,
    pub figures: Figures,
    pub facts: Facts,
    /// It has ended, and is still listed because the list is not to move.
    pub dead: bool,
    /// What it used lately, in percent. Nothing if that is nothing.
    pub spark: Option<Past>,
    /// How many times in a row it has been idle since.
    idle: u8,
}

#[derive(Clone, Debug)]
pub struct Row {
    /// Which of the items.
    pub item: usize,
    /// Including what is hidden beneath it.
    pub figures: Figures,
    /// The row it hangs from, in a tree.
    pub parent: Option<usize>,
    pub depth: usize,
    /// It is the last one that hangs there.
    pub last: bool,
    /// Whether it has started others, and if so, whether they are shown.
    pub open: Option<bool>,
}

/// All about one process.
pub struct Detail {
    pub key: ProcKey,
    /// As it was when it was last there.
    pub item: Item,
    pub parent: Option<Arc<str>>,
    pub flow: Option<Flow>,
    /// In percent of one core.
    pub cpu: Past,
    pub memory: Past,
    /// What the graph of its memory reaches up to.
    pub most_memory: f64,
    /// In seconds.
    pub age: u64,
}

/// A filter while it is being typed.
pub struct Typing {
    /// In characters.
    pub cursor: usize,
    before: String,
}

#[derive(Default)]
pub struct List {
    pub items: Vec<Item>,
    pub rows: Vec<Row>,
    /// Rows above the first one on the screen.
    pub start: usize,
    /// Which line on the screen is selected, counted from 1. 0 is none of them.
    pub selected: usize,
    /// The one that was before the box about it was opened.
    selected_before: usize,
    /// How many rows fit, without the lines that other things take. From the last draw.
    height: usize,
    pub paused: bool,
    pub followed: Option<ProcKey>,
    pub detail: Option<Detail>,
    pub filter: String,
    pub typing: Option<Typing>,
    /// Those whose children are not shown.
    closed: Set<ProcKey>,
    /// What was on the selected line when it was last drawn. Whatever is done is done to
    /// that one, whoever is there by now.
    pub target: Option<(ProcKey, Arc<str>)>,
}

/// Microseconds since 1970, as in `ProcKey::start_us`.
fn now_us() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_micros() as u64)
}

impl List {
    /// Takes over what is known about processes now.
    pub fn update(&mut self, view: &View, s: &Settings) {
        let now = now_us();
        let cores = view.cores.len().max(1) as f64;
        let scale = if s.per_core { 100.0 } else { 100.0 / cores };
        let shown = |p: &&Proc| !p.exited && !p.estimated;
        let mut by_key: Map<ProcKey, &Proc> = Map::default();
        by_key.reserve(view.procs.len());
        by_key.extend(view.procs.iter().filter(shown).map(|p| (p.key, p)));
        let figures = |p: &Proc| Figures {
            cpu: p.cpu.map(|c| c * scale),
            cpu_in_its_time: {
                let lived = now.saturating_sub(p.key.start_us).max(1_000_000) as f64 * 1000.0;
                p.cpu_ns.unwrap_or(0) as f64 * scale / lived
            },
            memory: p.facts.resident.or(p.memory),
            threads: p.facts.threads,
        };
        let paused = self.paused;
        self.items.retain_mut(|i| {
            let Some(p) = by_key.remove(&i.key).filter(|_| !i.dead) else {
                if !i.dead {
                    i.dead = true;
                    (i.figures.cpu, i.figures.memory) = (Some(0.0), Some(0));
                }
                return paused;
            };
            i.figures = figures(p);
            i.facts = p.facts;
            i.identity = p.identity.clone();
            true
        });
        if !paused {
            let new = by_key.into_values().map(|p| Item {
                key: p.key,
                identity: p.identity.clone(),
                figures: figures(p),
                facts: p.facts,
                dead: false,
                spark: None,
                idle: 0,
            });
            let known = self.items.len();
            self.items.extend(new);
            self.items[known..].sort_unstable_by_key(|i| i.key.pid);
            self.sort(s);
        }
        for i in &mut self.items {
            i.remember();
        }
        self.look_closely(view, now);
        self.arrange(s);
    }

    fn look_closely(&mut self, view: &View, now: u64) {
        let Some(d) = &mut self.detail else {
            return;
        };
        let proc = view.procs.iter().find(|p| p.key == d.key && !p.exited);
        let item = self.items.iter().find(|i| i.key == d.key && !i.dead);
        let (Some(proc), Some(item)) = (proc, item) else {
            d.item.dead = true;
            return;
        };
        d.item = item.clone();
        d.age = now.saturating_sub(d.key.start_us) / 1_000_000;
        d.flow = sys::flow_of(d.key).or(d.flow);
        d.cpu.push((proc.cpu.unwrap_or(0.0) * 100.0).min(100.0));
        let memory = item.figures.memory.unwrap_or(0) as f64;
        d.memory.push(memory);
        if d.most_memory < memory / 2.0 || d.most_memory > memory * 4.0 {
            d.most_memory = (memory * 2.0).min(view.memory.total as f64);
        }
    }

    fn compare(by: By, a: &Item, b: &Item) -> Ordering {
        match by {
            By::Pid => b.key.pid.cmp(&a.key.pid),
            By::Name => a.identity.comm.cmp(&b.identity.comm),
            By::Command => a.identity.command.cmp(&b.identity.command),
            By::User => a.identity.user.cmp(&b.identity.user),
            By::Threads | By::Memory | By::Cpu | By::CpuLazy => {
                List::compare_figures(by, &a.figures, &b.figures)
            }
        }
    }

    /// The largest first. Nothing if they are not what it is sorted by.
    fn compare_figures(by: By, a: &Figures, b: &Figures) -> Ordering {
        // As it is written, or the order would change for no reason that can be seen.
        let tenths = |f: &Figures| (f.cpu.unwrap_or(0.0) * 10.0).round();
        match by {
            By::Threads => b.threads.cmp(&a.threads),
            By::Memory => b.memory.cmp(&a.memory),
            By::Cpu => tenths(b).total_cmp(&tenths(a)),
            By::CpuLazy => b.cpu_in_its_time.total_cmp(&a.cpu_in_its_time),
            By::Pid | By::Name | By::Command | By::User => Ordering::Equal,
        }
    }

    fn sort(&mut self, s: &Settings) {
        // Those that are equal stay as they were.
        self.items.sort_by(|a, b| {
            let order = List::compare(s.sort, a, b);
            if s.reversed {
                order.reverse()
            } else {
                order
            }
        });
        if s.sort != By::CpuLazy || s.reversed || s.tree {
            return;
        }
        let cpu = |i: &Item| i.figures.cpu.unwrap_or(0.0);
        let first = self.items.iter().take(6).map(cpu).fold(0.0, f64::max);
        let much = if first > VERY_BUSY { first } else { BUSY };
        let mut busy: Vec<usize> = (0..self.items.len())
            .filter(|&i| cpu(&self.items[i]) > much)
            .collect();
        busy.sort_by(|a, b| cpu(&self.items[*b]).total_cmp(&cpu(&self.items[*a])));
        busy.truncate(BUSY_ONES);
        let keys: Vec<ProcKey> = busy.iter().map(|i| self.items[*i].key).collect();
        let place = |i: &Item| keys.iter().position(|k| *k == i.key);
        if !keys.is_empty() {
            self.items.sort_by_key(|i| place(i).unwrap_or(usize::MAX));
        }
    }

    /// From percent of the whole machine to percent of one core, or back.
    pub fn rescale(&mut self, per_core: bool, cores: usize) {
        let cores = cores.max(1) as f64;
        let by = if per_core { cores } else { 1.0 / cores };
        for f in self.items.iter_mut().map(|i| &mut i.figures) {
            f.cpu = f.cpu.map(|c| c * by);
            f.cpu_in_its_time *= by;
        }
    }

    /// After a change of what is shown or how: the order, and everything from there on.
    pub fn refresh(&mut self, s: &Settings) {
        self.sort(s);
        self.arrange(s);
    }

    /// Makes rows of the items.
    fn arrange(&mut self, s: &Settings) {
        let pattern = self.filter.strip_prefix('!').map(Pattern::new);
        let needle = self.filter.to_lowercase();
        let has = |text: &str| text.to_lowercase().contains(&needle);
        let matches = |i: &Item| {
            let id = &i.identity;
            let texts = [&*id.comm, &*id.command, &*id.user];
            match &pattern {
                _ if self.filter.is_empty() || self.filter == "!" => true,
                Some(None) => false,
                Some(Some(p)) => {
                    texts.iter().any(|t| p.finds(t)) || p.finds(&i.key.pid.to_string())
                }
                None => {
                    texts.iter().any(|t| has(t)) || i.key.pid.to_string().contains(&self.filter)
                }
            }
        };
        let kernel = |i: &Item| {
            cfg!(target_os = "linux") && [i.key.pid, i.identity.ppid].contains(&KTHREADD)
        };
        let listed = |i: &Item| !(s.hides_kernel && kernel(i));
        self.rows = if s.tree {
            self.tree(s, listed, matches)
        } else {
            let shown = |(_, i): &(usize, &Item)| listed(i) && matches(i);
            let items = self.items.iter().enumerate().filter(shown);
            let row = |(item, i): (usize, &Item)| Row {
                item,
                figures: i.figures,
                parent: None,
                depth: 0,
                last: false,
                open: None,
            };
            items.map(row).collect()
        };
        self.settle();
    }

    /// With a filter, those that match are each the top of a tree of their own.
    fn tree(
        &self,
        s: &Settings,
        listed: impl Fn(&Item) -> bool,
        matches: impl Fn(&Item) -> bool,
    ) -> Vec<Row> {
        let n = self.items.len();
        let here = |(i, item): (usize, &Item)| listed(item).then_some((item.key.pid, i));
        let by_pid: Map<i32, usize> = self.items.iter().enumerate().filter_map(here).collect();
        let mut children: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut tops = Vec::new();
        for (i, item) in self.items.iter().enumerate().filter(|(_, i)| listed(i)) {
            let parent = by_pid.get(&item.identity.ppid);
            // Nobody is older than who has started them. This also keeps a pid that was
            // used again from making a circle, which would never end.
            let older = |p: &&usize| {
                let (p, me) = (self.items[**p].key, item.key);
                (p.start_us, p.pid) < (me.start_us, me.pid) && p.pid != me.pid
            };
            match parent.filter(older) {
                Some(&p) => children[p].push(i),
                None => tops.push(i),
            }
        }
        // Parents first. Backwards, everybody comes before who has started them.
        let mut order = tops.clone();
        let mut at = 0;
        while at < order.len() {
            order.extend_from_slice(&children[order[at]]);
            at += 1;
        }
        let mut sums: Vec<Figures> = self.items.iter().map(|i| i.figures).collect();
        for &i in order.iter().rev() {
            let mut sum = sums[i];
            children[i].iter().for_each(|c| sum.add(&sums[*c]));
            sums[i] = sum;
        }
        let closed = |i: usize| !children[i].is_empty() && self.closed.contains(&self.items[i].key);
        let figures = |i: usize| {
            if closed(i) {
                sums[i]
            } else {
                self.items[i].figures
            }
        };
        let sort = |who: &mut Vec<usize>| {
            who.sort_by(|a, b| {
                let order = List::compare_figures(s.sort, &figures(*a), &figures(*b));
                if s.reversed {
                    order.reverse()
                } else {
                    order
                }
            });
        };
        if !self.filter.is_empty() {
            let mut found = Vec::new();
            let mut look = tops;
            look.reverse();
            while let Some(i) = look.pop() {
                if matches(&self.items[i]) {
                    found.push(i);
                } else {
                    look.extend(children[i].iter().rev());
                }
            }
            tops = found;
        }
        sort(&mut tops);

        let mut rows: Vec<Row> = Vec::with_capacity(n);
        // Who comes next, the row it hangs from, and whether it is the last one there.
        let mut next: Vec<(usize, Option<usize>, bool)> = Vec::new();
        let push = |next: &mut Vec<_>, who: &[usize], parent| {
            let all = who.iter().rev().enumerate();
            next.extend(all.map(|(at, &i)| (i, parent, at == 0)));
        };
        push(&mut next, &tops, None);
        while let Some((i, parent, last)) = next.pop() {
            let is_parent = !children[i].is_empty();
            rows.push(Row {
                item: i,
                figures: figures(i),
                parent,
                depth: parent.map_or(0, |p| rows[p].depth + 1),
                last,
                open: is_parent.then(|| !closed(i)),
            });
            if is_parent && !closed(i) {
                let mut below = children[i].clone();
                sort(&mut below);
                push(&mut next, &below, Some(rows.len() - 1));
            }
        }
        rows
    }

    /// The lines of a tree that lead to this row, cut off after `width` columns.
    pub fn branch(&self, at: usize, width: usize) -> String {
        let row = &self.rows[at];
        // Only those that there is room for. The others are to the right of them.
        let room = width / 3 + 1;
        let mut above = Vec::new();
        let mut up = row.parent;
        while let Some(p) = up {
            if self.rows[p].depth < room {
                above.push(self.rows[p].last);
            }
            up = self.rows[p].parent;
        }
        let mut out = String::new();
        for last in above.iter().rev() {
            out.push_str(if *last { "   " } else { " │ " });
        }
        if row.depth <= room {
            out.push_str(match (row.open, row.last) {
                (Some(true), _) => "[-]─",
                (Some(false), _) => "[+]─",
                (None, true) => " └─",
                (None, false) => " ├─",
            });
        }
        out
    }

    // ── Where on the screen ──

    /// Whether there is a line below that says that it is not an ordinary list.
    pub fn has_banner(&self) -> bool {
        self.paused || self.followed.is_some()
    }

    /// How many rows are on the screen.
    pub fn page(&self) -> usize {
        let detail = if self.detail.is_some() { DETAIL } else { 0 };
        let taken = usize::from(detail) + usize::from(self.has_banner());
        self.height.saturating_sub(taken).max(1)
    }

    /// `height` is that of the whole panel.
    pub fn resize(&mut self, height: u16) {
        self.height = usize::from(height.saturating_sub(3));
        self.settle();
    }

    fn row_of(&self, key: ProcKey) -> Option<usize> {
        self.rows.iter().position(|r| self.items[r.item].key == key)
    }

    pub fn is_detailed(&self, key: ProcKey) -> bool {
        self.detail.as_ref().is_some_and(|d| d.key == key)
    }

    /// Puts a row in the middle, as far as there is enough above and below it. Returns the
    /// line that it is on.
    fn center(&mut self, row: usize) -> usize {
        let end = self.rows.len().saturating_sub(self.page());
        self.start = (row + 1).saturating_sub(self.page().div_ceil(2)).min(end);
        row - self.start + 1
    }

    /// Keeps within what there is, and with who is followed.
    fn settle(&mut self) {
        if let Some(key) = self.followed {
            match self.row_of(key) {
                // While it is paused, nothing moves by itself.
                Some(_) if self.paused => {}
                Some(row) => {
                    let line = self.center(row);
                    self.selected = if self.is_detailed(key) { 0 } else { line };
                }
                None => {
                    self.followed = None;
                    if self.detail.is_none() {
                        self.selected = 0;
                    }
                }
            }
        }
        let n = self.rows.len();
        self.start = self.start.min(n.saturating_sub(self.page()));
        self.selected = self.selected.min(self.page()).min(n);
    }

    pub fn is_at_end(&self) -> bool {
        self.selected >= self.page() && self.start + self.page() >= self.rows.len()
    }

    /// What is on the selected line by now.
    pub fn selected_item(&self) -> Option<&Item> {
        let line = self.selected.checked_sub(1)?;
        Some(&self.items[self.rows.get(self.start + line)?.item])
    }

    /// The line that stands for the process, selected or followed.
    pub fn position(&self) -> usize {
        let followed = self.followed.and_then(|k| self.row_of(k));
        match followed {
            Some(row) if self.selected == 0 => row + 1,
            _ => self.start + self.selected,
        }
    }

    /// Before the selection moves: it comes out of the box about a process that is
    /// followed, and who moves does not follow any more.
    fn let_go(&mut self) {
        if let Some(key) = self.followed {
            if self.selected == 0 && self.is_detailed(key) {
                if let Some(row) = self.row_of(key) {
                    self.selected = (row + 1).saturating_sub(self.start).min(self.page());
                }
            }
            if !self.paused {
                self.followed = None;
            }
        }
    }

    pub fn go(&mut self, to: Move) {
        self.let_go();
        let (page, n) = (self.page(), self.rows.len());
        let end = n.saturating_sub(page);
        match to {
            Move::Up if self.selected == 1 && self.start > 0 => self.start -= 1,
            Move::Up => {
                self.selected = self.selected.saturating_sub(1);
                self.selected_before = 0;
            }
            Move::Down if self.selected == 0 && self.selected_before > 0 => {
                self.selected = std::mem::take(&mut self.selected_before);
            }
            Move::Down if self.selected >= page => self.start = (self.start + 1).min(end),
            Move::Down => self.selected = (self.selected + 1).min(n),
            Move::PageUp if self.start == 0 => self.selected = 0,
            Move::PageUp => self.start = self.start.saturating_sub(page),
            Move::PageDown if self.start >= end && self.selected > 0 => self.selected = page.min(n),
            Move::PageDown => self.start = (self.start + page).min(end),
            Move::Home => {
                self.start = 0;
                self.selected = self.selected.min(1);
            }
            Move::End => {
                self.start = end;
                if self.selected > 0 {
                    self.selected = page.min(n);
                }
            }
            Move::Scroll(by) => self.start = self.start.saturating_add_signed(by).min(end),
            Move::ToLine(line) => self.selected = line.min(page).min(n),
            Move::ToShare(share) => {
                self.start = ((end as f64 * share.clamp(0.0, 1.0)).round() as usize).min(end);
            }
        }
    }

    // ── What keys do ──

    pub fn select_nothing(&mut self) {
        self.let_go();
        self.selected = 0;
    }

    pub fn follow(&mut self) {
        let detailed = self.detail.as_ref().map(|d| d.key);
        let target = match self.selected {
            0 => detailed,
            _ => self.target.as_ref().map(|t| t.0),
        };
        match target {
            Some(key) if self.followed != Some(key) => {
                self.followed = Some(key);
                // Once, and then it holds still if it is paused.
                let paused = std::mem::take(&mut self.paused);
                self.settle();
                self.paused = paused;
                self.settle();
            }
            _ => {
                let line = self.followed.take().and_then(|k| self.row_of(k));
                if let Some(row) = line {
                    self.selected = self.center(row);
                }
                self.settle();
            }
        }
    }

    /// Opens the box about the selected process, or closes it.
    pub fn toggle_detail(&mut self, view: &View, s: &Settings) {
        let target = self.target.as_ref().map(|t| t.0);
        let other = target.filter(|k| self.selected > 0 && !self.is_detailed(*k));
        if let Some(item) = other.and_then(|k| self.items.iter().find(|i| i.key == k)) {
            let parent = self.items.iter().find(|i| i.key.pid == item.identity.ppid);
            self.detail = Some(Detail {
                key: item.key,
                item: item.clone(),
                parent: parent.map(|p| p.identity.comm.clone()),
                flow: None,
                cpu: Past::new(1024),
                memory: Past::new(512),
                most_memory: 0.0,
                age: 0,
            });
            if s.follows_detailed {
                self.followed = Some(item.key);
            }
            self.selected_before = std::mem::take(&mut self.selected);
            self.look_closely(view, now_us());
        } else if let Some(d) = self.detail.take() {
            let was_followed = self.followed.take_if(|f| *f == d.key).is_some();
            let row = self
                .row_of(d.key)
                .filter(|_| was_followed || s.follows_detailed);
            self.selected = match row {
                Some(row) => self.center(row),
                None => std::mem::take(&mut self.selected_before),
            };
            self.selected_before = 0;
        }
        self.settle();
    }

    /// Shows or hides what hangs from the selected row, `None` being the other of the two.
    pub fn set_open(&mut self, open: Option<bool>, s: &Settings) {
        let Some(key) = self.in_hand() else {
            return;
        };
        if open.unwrap_or(self.closed.contains(&key)) {
            self.closed.remove(&key);
        } else {
            self.closed.insert(key);
        }
        self.refresh_around(key, s);
    }

    /// The same for everything that hangs from it.
    pub fn toggle_children(&mut self, s: &Settings) {
        let Some(key) = self.in_hand() else {
            return;
        };
        let children = self.items.iter().filter(|i| i.identity.ppid == key.pid);
        for child in children {
            if !self.closed.remove(&child.key) {
                self.closed.insert(child.key);
            }
        }
        self.refresh_around(key, s);
    }

    /// Hides all but the first two levels, or shows everything if that is the case.
    pub fn toggle_all(&mut self, s: &Settings) {
        let pids: Set<i32> = self.items.iter().map(|i| i.key.pid).collect();
        let parents: Set<i32> = self.items.iter().map(|i| i.identity.ppid).collect();
        let below = |i: &&Item| parents.contains(&i.key.pid) && pids.contains(&i.identity.ppid);
        let keys: Vec<ProcKey> = self.items.iter().filter(below).map(|i| i.key).collect();
        let close = keys.iter().any(|k| !self.closed.contains(k));
        for key in keys {
            if close {
                self.closed.insert(key);
            } else {
                self.closed.remove(&key);
            }
        }
        match self.in_hand() {
            Some(key) => self.refresh_around(key, s),
            None => self.refresh(s),
        }
    }

    /// Who the next key is about: the selected one, or the one that is followed in the
    /// box about it.
    fn in_hand(&self) -> Option<ProcKey> {
        match self.selected {
            0 => self.followed,
            _ => self.target.as_ref().map(|t| t.0),
        }
    }

    /// The selection stays with this one.
    fn refresh_around(&mut self, key: ProcKey, s: &Settings) {
        self.arrange(s);
        if let Some(row) = self.row_of(key).filter(|_| self.selected > 0) {
            if row < self.start || row >= self.start + self.page() {
                self.center(row);
            }
            self.selected = row - self.start + 1;
        }
    }

    pub fn set_paused(&mut self, paused: bool, s: &Settings) {
        self.paused = paused;
        if !paused {
            self.items.retain(|i| !i.dead);
            self.refresh(s);
        }
        self.settle();
    }

    // ── The filter ──

    pub fn start_typing(&mut self) {
        self.typing = Some(Typing {
            cursor: self.filter.chars().count(),
            before: self.filter.clone(),
        });
    }

    pub fn stop_typing(&mut self, keep: bool, s: &Settings) {
        if let Some(t) = self.typing.take().filter(|_| !keep) {
            self.filter = t.before;
            self.arrange(s);
        }
    }

    pub fn clear_filter(&mut self, s: &Settings) {
        self.filter.clear();
        self.arrange(s);
    }

    /// Where in the text the cursor is, in bytes.
    fn byte_at(&self, cursor: usize) -> usize {
        let mut chars = self.filter.char_indices();
        chars.nth(cursor).map_or(self.filter.len(), |(at, _)| at)
    }

    pub fn edit(&mut self, edit: Edit, s: &Settings) {
        let Some(cursor) = self.typing.as_ref().map(|t| t.cursor) else {
            return;
        };
        let end = self.filter.chars().count();
        let cursor = match edit {
            Edit::Insert(text) => {
                let room = crate::app::FILTER_HOLDS.saturating_sub(end);
                let text: String = text.chars().take(room).collect();
                self.filter.insert_str(self.byte_at(cursor), &text);
                cursor + text.chars().count()
            }
            Edit::Backspace if cursor > 0 => {
                self.filter.remove(self.byte_at(cursor - 1));
                cursor - 1
            }
            Edit::Delete if cursor < end => {
                self.filter.remove(self.byte_at(cursor));
                cursor
            }
            Edit::Backspace | Edit::Delete => cursor,
            Edit::Left => cursor.saturating_sub(1),
            Edit::Right => (cursor + 1).min(end),
            Edit::Home => 0,
            Edit::End => end,
        };
        if let Some(t) = &mut self.typing {
            t.cursor = cursor;
        }
        self.arrange(s);
    }
}

pub enum Edit<'a> {
    Insert(&'a str),
    Backspace,
    Delete,
    Left,
    Right,
    Home,
    End,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Move {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
    /// Without the selection.
    Scroll(isize),
    ToLine(usize),
    /// 0.0..=1.0 of the way down.
    ToShare(f64),
}

impl Item {
    /// Keeps a graph of what it uses, from when it uses anything to when it has not for a
    /// while.
    fn remember(&mut self) {
        let cpu = self.figures.cpu.unwrap_or(0.0);
        if cpu < 0.05 && self.spark.is_none() {
            return;
        }
        self.idle = if cpu < 0.1 {
            self.idle.saturating_add(1)
        } else {
            0
        };
        if usize::from(self.idle) >= SPARK {
            (self.spark, self.idle) = (None, 0);
            return;
        }
        let spark = self.spark.get_or_insert_with(|| Past::new(SPARK));
        // A little is to be seen as well.
        spark.push(if (0.1..5.0).contains(&cpu) {
            5.0
        } else {
            cpu.round()
        });
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// `cpu`: cores in use.
    pub fn proc(pid: i32, ppid: i32, comm: &str, cpu: f64) -> Proc {
        let mut p = crate::app::tests::proc(pid, comm, cpu, 1);
        p.identity = Arc::new(Identity {
            comm: comm.into(),
            command: format!("/bin/{comm} --all").into(),
            user: "me".into(),
            ppid,
            ..Identity::default()
        });
        p.key.start_us = pid as u64;
        p.cpu_ns = Some(0);
        p.facts.threads = Some(1);
        p
    }

    fn view(procs: &[Proc]) -> View {
        View {
            cores: vec![0.0; 4],
            ..View::of(procs.to_vec())
        }
    }

    fn by(sort: &str) -> Settings {
        Settings::parse(&format!("proc_sorting = \"{sort}\"\nproc_per_core = true"))
    }

    fn list(procs: &[Proc], s: &Settings) -> List {
        let mut l = List::default();
        l.resize(13); // ten rows
        l.update(&view(procs), s);
        l
    }

    fn pids(l: &List) -> Vec<i32> {
        let pid = |r: &Row| l.items[r.item].key.pid;
        l.rows.iter().map(pid).collect()
    }

    /// As drawing does.
    fn drawn(l: &mut List) {
        let selected = l.selected_item();
        l.target = selected.map(|i| (i.key, i.identity.comm.clone()));
    }

    fn selected(l: &List) -> Option<i32> {
        l.selected_item().map(|i| i.key.pid)
    }

    #[test]
    fn each_order_has_the_largest_first_and_names_from_a_to_z() {
        let mut procs = [
            proc(1, 0, "b", 0.2),
            proc(2, 1, "c", 0.3),
            proc(3, 1, "a", 0.1),
        ];
        (procs[0].memory, procs[2].memory) = (Some(9 << 20), None);
        (procs[1].facts.threads, procs[2].facts.threads) = (Some(3), Some(7));
        for (sort, want) in [
            ("pid", [3, 2, 1]),
            ("program", [3, 1, 2]),
            ("arguments", [3, 1, 2]),
            ("threads", [3, 2, 1]),
            ("memory", [1, 2, 3]),
            ("cpu direct", [2, 1, 3]),
        ] {
            let mut s = by(sort);
            assert_eq!(pids(&list(&procs, &s)), want, "{sort}");
            s.reversed = true;
            let back = pids(&list(&procs, &s));
            assert_eq!(back.first(), want.last(), "{sort} reversed");
        }
    }

    #[test]
    fn whoever_used_the_most_in_its_time_is_first_unless_somebody_is_busy() {
        let mut procs: Vec<Proc> = (1..=8).map(|i| proc(i, 0, "a", 0.0)).collect();
        for p in &mut procs {
            p.cpu_ns = Some(1_000_000 * p.key.pid as u64);
        }
        let s = by("cpu lazy");
        assert_eq!(pids(&list(&procs, &s)), [8, 7, 6, 5, 4, 3, 2, 1]);
        (procs[0].cpu, procs[2].cpu) = (Some(0.2), Some(0.25));
        assert_eq!(pids(&list(&procs, &s)), [3, 1, 8, 7, 6, 5, 4, 2]);
    }

    #[test]
    fn percent_are_of_all_cores_or_of_one() {
        let mut s = Settings::parse("proc_per_core = false");
        let mut l = list(&[proc(1, 0, "a", 1.0)], &s);
        assert_eq!(l.items[0].figures.cpu, Some(25.0));
        s.per_core = true;
        l.rescale(true, 4);
        assert_eq!(l.items[0].figures.cpu, Some(100.0));
        l.rescale(false, 4);
        assert_eq!(l.items[0].figures.cpu, Some(25.0));
    }

    #[test]
    fn what_is_not_known_stays_unknown() {
        let mut p = proc(1, 0, "a", 0.0);
        (p.cpu, p.memory, p.facts.threads) = (None, None, None);
        let l = list(&[p], &by("memory"));
        let f = l.rows[0].figures;
        assert_eq!((f.cpu, f.memory, f.threads), (None, None, None));
    }

    #[test]
    fn the_selection_keeps_to_the_rows_that_there_are() {
        let procs: Vec<Proc> = (1..=25).map(|i| proc(i, 0, "a", 0.0)).collect();
        let mut l = list(&procs, &by("pid"));
        let mut steps = |moves: &[Move]| {
            moves.iter().for_each(|m| l.go(*m));
            (l.start, l.selected)
        };
        assert_eq!(steps(&[Move::Up]), (0, 0));
        assert_eq!(steps(&[Move::Down]), (0, 1));
        assert_eq!(steps(&[Move::Down; 9]), (0, 10));
        assert_eq!(steps(&[Move::Down]), (1, 10));
        assert_eq!(steps(&[Move::PageDown]), (11, 10));
        assert_eq!(steps(&[Move::PageDown; 2]), (15, 10));
        assert_eq!(steps(&[Move::Down]), (15, 10));
        assert_eq!(steps(&[Move::Home]), (0, 1));
        assert_eq!(steps(&[Move::End]), (15, 10));
        assert_eq!(steps(&[Move::ToLine(3), Move::Scroll(-99)]), (0, 3));
        assert_eq!(steps(&[Move::ToShare(0.5)]), (8, 3));
        // Only a few are left.
        l.update(&view(&procs[..2]), &by("pid"));
        assert_eq!((l.start, l.selected), (0, 2));
        l.update(&view(&[]), &by("pid"));
        assert_eq!((l.start, l.selected, selected(&l)), (0, 0, None));
        for m in [Move::Down, Move::End, Move::PageUp, Move::ToLine(4)] {
            l.go(m);
            assert_eq!((l.start, l.selected), (0, 0));
        }
    }

    fn family() -> Vec<Proc> {
        vec![
            proc(1, 0, "init", 0.0),
            proc(10, 1, "shell", 0.1),
            proc(11, 10, "make", 0.2),
            proc(12, 11, "cc", 0.3),
            proc(13, 10, "top", 0.1),
            proc(20, 1, "web", 0.4),
        ]
    }

    fn drawing(l: &List) -> Vec<String> {
        let rows = l.rows.iter().enumerate();
        rows.map(|(at, r)| format!("{}{}", l.branch(at, 30), l.items[r.item].key.pid))
            .collect()
    }

    #[test]
    fn a_tree_shows_who_was_started_by_whom() {
        let mut s = by("cpu direct");
        s.tree = true;
        let mut l = list(&family(), &s);
        let all = [
            "[-]─1",
            "    ├─20",
            "   [-]─10",
            "      [-]─11",
            "       │  └─12",
            "       └─13",
        ];
        let plain = |lines: &[String]| -> Vec<String> {
            lines.iter().map(|l| l.replace([' ', '│'], "")).collect()
        };
        let want: Vec<String> = all.iter().map(|l| l.replace([' ', '│'], "")).collect();
        assert_eq!(plain(&drawing(&l)), want);
        assert_eq!(l.rows[4].depth, 3);

        // What is hidden counts for the one that hides it.
        l.go(Move::ToLine(3));
        drawn(&mut l);
        l.set_open(Some(false), &s);
        assert_eq!(pids(&l), [1, 10, 20]);
        let shell = l.rows[1].figures.cpu.unwrap();
        assert!((shell - 70.0).abs() < 0.01, "{shell}");
        assert_eq!(selected(&l), Some(10), "the selection goes with it");
        drawn(&mut l);
        l.set_open(None, &s);
        assert_eq!(l.rows.len(), 6);
        l.toggle_all(&s);
        assert_eq!(pids(&l), [1, 10, 20]);
        l.toggle_all(&s);
        assert_eq!(l.rows.len(), 6);
    }

    #[test]
    fn processes_that_name_each_other_as_parent_do_not_make_a_circle() {
        let mut s = by("pid");
        s.tree = true;
        let procs = [
            proc(5, 6, "a", 0.0),
            proc(6, 5, "b", 0.0),
            proc(7, 7, "c", 0.0),
        ];
        let l = list(&procs, &s);
        let mut all = pids(&l);
        all.sort();
        assert_eq!(all, [5, 6, 7]);
    }

    #[test]
    fn a_filter_finds_names_arguments_users_and_numbers() {
        let mut s = by("pid");
        let mut l = list(&family(), &s);
        let mut found = |text: &str, s: &Settings| {
            l.filter = text.into();
            l.refresh(s);
            pids(&l)
        };
        assert_eq!(found("MAKE", &s), [11]);
        assert_eq!(found("bin/to", &s), [13]);
        assert_eq!(found("20", &s), [20]);
        assert_eq!(found("me", &s).len(), 6, "all are mine");
        assert_eq!(found("!^(web|cc)$", &s), [20, 12]);
        assert_eq!(found("!(", &s), [0; 0], "no pattern, and it finds nobody");
        assert_eq!(found("!", &s).len(), 6);
        // In a tree with what they have started.
        s.tree = true;
        assert_eq!(found("make", &s), [11, 12]);
    }

    #[test]
    fn a_filter_is_kept_or_put_back() {
        let s = by("pid");
        let mut l = list(&family(), &s);
        l.edit(Edit::Insert("lost"), &s); // nobody is typing one
        assert_eq!(l.filter, "");
        l.start_typing();
        for e in [
            Edit::Insert("wéx"),
            Edit::Backspace,
            Edit::Left,
            Edit::Delete,
            Edit::Insert("e"),
            Edit::End,
            Edit::Right,
            Edit::Insert("b"),
            Edit::Home,
            Edit::Left,
            Edit::Backspace,
        ] {
            l.edit(e, &s);
        }
        assert_eq!((l.filter.as_str(), pids(&l)), ("web", vec![20]));
        l.stop_typing(true, &s);
        l.start_typing();
        l.edit(Edit::Insert("nobody"), &s);
        assert!(l.rows.is_empty());
        l.stop_typing(false, &s);
        assert_eq!((l.filter.as_str(), l.rows.len()), ("web", 1));
        l.clear_filter(&s);
        assert_eq!(l.rows.len(), 6);
    }

    #[test]
    fn a_paused_list_holds_still_and_marks_who_has_ended() {
        let s = by("cpu direct");
        let mut l = list(&family(), &s);
        let before = pids(&l);
        l.set_paused(true, &s);
        let mut later = family();
        later.remove(1);
        later[0].cpu = Some(3.0);
        later.push(proc(99, 1, "new", 2.0));
        l.update(&view(&later), &s);
        assert_eq!(pids(&l), before);
        let shell = l.items.iter().find(|i| i.key.pid == 10).unwrap();
        assert!(shell.dead);
        l.set_paused(false, &s);
        l.update(&view(&later), &s);
        assert_eq!(pids(&l)[..2], [1, 99]);
        assert!(!pids(&l).contains(&10));
    }

    #[test]
    fn who_is_followed_stays_selected_wherever_it_goes() {
        let s = by("cpu direct");
        let mut l = list(&family(), &s);
        l.go(Move::ToLine(2));
        drawn(&mut l);
        assert_eq!(selected(&l), Some(12));
        l.follow();
        let mut later = family();
        later[3].cpu = Some(0.0);
        l.update(&view(&later), &s);
        assert_eq!(selected(&l), Some(12));
        assert_ne!(l.selected, 2);
        // Without that, the line is what stays.
        l.follow();
        let line = l.selected;
        l.update(&view(&family()), &s);
        assert_eq!(l.selected, line);
        // It ends.
        l.follow();
        later.remove(3);
        l.update(&view(&later), &s);
        assert_eq!(l.followed, None);
    }

    #[test]
    fn the_box_about_one_opens_and_the_selection_comes_back() {
        let s = by("pid");
        let (mut l, v) = (list(&family(), &s), view(&family()));
        l.toggle_detail(&v, &s);
        assert!(l.detail.is_none(), "nobody is selected");
        l.go(Move::ToLine(4));
        drawn(&mut l);
        l.toggle_detail(&v, &s);
        let d = l.detail.as_ref().unwrap();
        assert_eq!((d.key.pid, d.parent.as_deref()), (11, Some("shell")));
        // It takes eight of ten lines, and it says in one that it is followed.
        assert_eq!((l.selected, l.page()), (0, 1));
        let mut later = family();
        later.remove(2);
        l.update(&view(&later), &s);
        assert!(l.detail.as_ref().unwrap().item.dead);
        drawn(&mut l);
        l.toggle_detail(&v, &s);
        assert!(l.detail.is_none());
        assert_eq!(l.selected, 4);
    }

    #[test]
    fn small_graphs_are_kept_for_those_that_do_something() {
        let s = by("pid");
        let mut procs = [proc(1, 0, "a", 0.0), proc(2, 0, "b", 0.5)];
        let mut l = list(&procs, &s);
        let spark = |l: &List, pid| {
            let item = l.items.iter().find(|i| i.key.pid == pid).unwrap();
            item.spark.as_ref().and_then(Past::last)
        };
        assert_eq!((spark(&l, 1), spark(&l, 2)), (None, Some(50.0)));
        procs[1].cpu = Some(0.0);
        for _ in 0..SPARK - 1 {
            l.update(&view(&procs), &s);
        }
        assert_eq!(spark(&l, 2), Some(0.0));
        l.update(&view(&procs), &s);
        assert_eq!(spark(&l, 2), None);
    }
}
