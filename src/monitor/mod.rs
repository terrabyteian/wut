//! The machine at a glance: the view of btop, with its keys, and its colors and
//! settings if there are any. What is different is what it costs.
//!
//! Here is what there is to show and what keys do. How it looks is in `draw`.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};

use crate::app::{Action, Pace, Pane, INTERVAL_MS};
use crate::fast::Map;
use crate::heat::{Heat, Part};
use crate::model::{Parts, View};
use crate::screen::is_plain;
use crate::settings::{By, Look, Panel, Settings};
use crate::sys::{self, Audience, Host, Kind, ProcKey, Wants};

mod dialog;
mod draw;
mod layout;
mod list;
mod network;
mod past;
mod text;

use dialog::{Dialog, Open};
use layout::{Contents, Layout};
use list::{Edit, List, Move};
use network::{Network, WIDE};
use past::Past;

pub use draw::{draw, draw_clock};

/// Values for the graph of a core, which is never wide.
const NARROW: usize = 64;
/// Steps of the interval, and how close together presses have to be for large ones.
const STEP_MS: u64 = 100;
const LARGE_STEP_MS: u64 = 1000;
const HELD: Duration = Duration::from_millis(200);

/// What can be asked for, by a key or by a click on a button that stands for it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Command {
    Quit,
    Go(Pane),
    Menu,
    Help,
    /// What btop has a menu for.
    Options,
    Toggle(Panel),
    Preset {
        back: bool,
    },
    Reload,
    Slower,
    Faster,
    Io,
    Disks,
    Interface {
        back: bool,
    },
    Zero,
    ScaleAdapts,
    ScaleShared,
    Filter,
    ClearFilter,
    Sort {
        back: bool,
    },
    Tree,
    Reverse,
    PerCore,
    MemoryInBytes,
    Pause,
    Follow,
    Move(Move),
    Detail,
    /// `None` is the other of the two.
    Branch(Option<bool>),
    Children,
    AllBranches,
    Signal(i32),
    Signals,
    Nice,
    /// In a dialog.
    Answer(dialog::Answer),
}

/// What is known about the machine.
#[derive(Clone, Copy)]
pub struct Seen<'a> {
    pub view: &'a View,
    pub host: &'a Host,
}

/// What graphs are made from, apart from those of processes and the network.
#[derive(Default)]
struct Pasts {
    cpu: Past,
    cores: Vec<Past>,
    temperature: Past,
    core_temperatures: Vec<Past>,
    cards: Vec<CardPast>,
    used: Past,
    available: Past,
    cached: Past,
    free: Past,
    swap_used: Past,
    swap_free: Past,
    drives: Map<Arc<str>, DrivePast>,
}

struct CardPast {
    busy: Past,
    memory: Past,
    memory_busy: Past,
    temperature: Past,
}

struct DrivePast {
    busy: Past,
    read: Past,
    written: Past,
    both: Past,
}

#[derive(Default)]
pub struct Monitor {
    pub look: Look,
    /// From the command line, where it counts for more than what is in the settings.
    interval: Option<u64>,
    /// Which of the presets is shown, if it is one.
    preset: Option<usize>,
    past: Pasts,
    list: List,
    network: Network,
    /// When there was a new value for the graphs.
    updated: Option<Instant>,
    /// Whether it was on the screen at that time.
    was_shown: bool,
    /// The most that the processor was seen to draw.
    most_watts: f64,
    clock: String,
    /// Where that was in the last frame.
    clock_area: Option<Rect>,
    open: Option<Open>,
    /// What was clickable in the last frame. Later ones are on top.
    buttons: Vec<(Rect, Command)>,
    layout: Layout,
    /// The scroll bar is being moved.
    dragging: bool,
    last_step: Option<(Command, Instant)>,
}

/// A share in whole percents.
fn percent(part: u64, whole: u64) -> f64 {
    (part as f64 * 100.0 / whole.max(1) as f64).round()
}

/// The processor's temperatures, if they are known.
fn cpu_part(heat: &Heat) -> Option<&Part> {
    heat.parts.iter().find(|p| p.kind == Kind::Cpu)
}

/// That of a graphics card, which has the same name there. If there is only one, it can
/// be no other.
fn card_part(view: &View, card: usize) -> Option<&Part> {
    let cards = &view.machine.as_ref()?.cards;
    let parts = || view.heat.parts.iter().filter(|p| p.kind == Kind::Gpu);
    let same = parts().find(|p| p.name == cards.get(card).map_or("".into(), |c| c.name.clone()));
    let mut only = parts().filter(|_| cards.len() == 1);
    same.or(only.next().filter(|_| only.next().is_none()))
}

/// The temperature of each core, by logical cpu id. Sensors say which core they are on,
/// and nothing is made up for a core that none of them names.
fn core_temperatures<'a>(part: &'a Part, host: &'a Host) -> impl Iterator<Item = Option<f64>> + 'a {
    let number = |name: &str| name.strip_prefix("Core ")?.parse::<u32>().ok();
    let sensors = part.sensors.iter();
    let known: Vec<(u32, f64)> = sensors
        .filter_map(|(name, trace)| Some((number(name)?, trace.now)))
        .collect();
    host.core_ids
        .iter()
        .map(move |id| known.iter().find(|(n, _)| n == id).map(|k| k.1))
}

impl Monitor {
    pub fn take_on(&mut self, look: Look, interval: Option<u64>) {
        self.look = look;
        self.interval = interval.or(self.interval);
        if let Some(ms) = self.interval {
            self.look.settings.interval_ms = ms;
        }
        self.preset = None;
        self.network.chosen = None;
        self.network.update(&[], &self.look.settings);
        self.list.refresh(&self.look.settings);
    }

    pub fn pace(&self) -> Pace {
        Pace {
            ms: self.look.settings.interval_ms,
            wants: Wants {
                apps: false,
                machine: true,
                cards: self.look.settings.cards_shown() > 0,
            },
        }
    }

    pub fn audience(&self) -> Audience {
        if self.look.settings.shows_temperatures || self.look.settings.shows_watts {
            Audience::Main
        } else {
            Audience::Nobody
        }
    }

    fn contents(&self, Seen { view, .. }: Seen) -> Contents {
        let cards = view.machine.iter().flat_map(|m| &m.cards);
        Contents {
            cores: view.cores.len(),
            cards: cards
                .enumerate()
                .map(|(i, c)| draw::card_lines(c, card_part(view, i)))
                .collect(),
            temperatures: cpu_part(&view.heat).is_some(),
        }
    }

    /// Whether there is room for it. If not, other panes may still have enough.
    pub fn fits(&self, area: Rect) -> bool {
        let (w, h) = layout::least(&self.look.settings, &Contents::default());
        area.width >= w && area.height >= h
    }

    // ── What there is to show ──

    /// Also called while another pane is shown, so that the graphs have no gap.
    pub fn update(&mut self, seen: Seen, shown: bool, now: Instant) {
        let view = seen.view;
        if shown && !self.was_shown {
            self.updated = None;
        }
        self.was_shown = shown;
        let interval = Duration::from_millis(self.look.settings.interval_ms);
        // Samples do not come at exactly the same distance.
        let due = |t: Instant| now.saturating_duration_since(t) >= interval.mul_f64(0.9);
        if view.process_count() == 0 || !self.updated.is_none_or(due) {
            return;
        }
        self.remember(seen);
        // The first sample has no rates yet. The one with them comes soon.
        let has_rates = view.procs.iter().any(|p| p.cpu.is_some());
        let links = view.machine.iter().flat_map(|m| &m.links);
        let waits = shown && links.clone().count() > 0 && links.clone().all(|l| l.rate.is_none());
        self.updated = (has_rates && !waits).then_some(now);
        if shown {
            self.look.follow_theme();
            self.list.update(view, &self.look.settings);
        }
    }

    fn remember(&mut self, Seen { view, host }: Seen) {
        let past = &mut self.past;
        let whole = |share: f64| (share * 100.0).round();
        let wide = |p: &mut Past, value: f64| {
            if p.last().is_none() {
                *p = Past::new(WIDE);
            }
            p.push(value);
        };
        if view.procs.iter().any(|p| p.cpu.is_some()) {
            wide(&mut past.cpu, whole(view.cpu()));
            past.cores
                .resize_with(view.cores.len(), || Past::new(NARROW));
            for (p, busy) in past.cores.iter_mut().zip(&view.cores) {
                p.push(whole(*busy));
            }
        }
        let m = &view.memory;
        for (p, bytes, of) in [
            (&mut past.used, m.used(), m.total),
            (&mut past.available, m.available(), m.total),
            (&mut past.cached, m.cached, m.total),
            (&mut past.free, m.free, m.total),
            (&mut past.swap_used, m.swap_used, m.swap_total),
            (
                &mut past.swap_free,
                m.swap_total.saturating_sub(m.swap_used),
                m.swap_total,
            ),
        ] {
            wide(p, percent(bytes, of));
        }
        if let Some(part) = cpu_part(&view.heat) {
            wide(&mut past.temperature, part.heat.now);
            let cores = host.core_ids.len();
            past.core_temperatures
                .resize_with(cores, || Past::new(NARROW));
            let now = core_temperatures(part, host);
            for (p, celsius) in past.core_temperatures.iter_mut().zip(now) {
                celsius.into_iter().for_each(|c| p.push(c));
            }
            self.most_watts = self.most_watts.max(part.watts.unwrap_or(0.0));
        }
        let Some(Parts {
            mounts,
            links,
            cards,
            ..
        }) = &view.machine
        else {
            return;
        };
        past.cards.resize_with(cards.len(), || CardPast {
            busy: Past::new(WIDE),
            memory: Past::new(NARROW),
            memory_busy: Past::new(NARROW),
            temperature: Past::new(NARROW),
        });
        for (i, (p, card)) in past.cards.iter_mut().zip(cards).enumerate() {
            if let Some(gpu) = card.gpu {
                p.busy.push(whole(gpu.busy));
                if let Some(total) = gpu.memory_total {
                    p.memory.push(percent(gpu.memory, total));
                }
            }
            card.more
                .memory_busy
                .iter()
                .for_each(|b| p.memory_busy.push(whole(*b)));
            let part = card_part(view, i);
            part.iter()
                .for_each(|part| p.temperature.push(part.heat.now));
        }
        past.drives
            .retain(|path, _| mounts.iter().any(|m| m.path == *path));
        for (path, io) in mounts.iter().filter_map(|m| Some((&m.path, m.io?))) {
            let p = past
                .drives
                .entry(path.clone())
                .or_insert_with(|| DrivePast {
                    busy: Past::new(WIDE),
                    read: Past::new(WIDE),
                    written: Past::new(WIDE),
                    both: Past::new(WIDE),
                });
            p.busy.push(whole(io.busy));
            p.read.push(io.read);
            p.written.push(io.written);
            p.both.push(io.read + io.written);
        }
        self.network.update(links, &self.look.settings);
    }

    pub fn clock_moved(&mut self, host: &Host) -> bool {
        let before = std::mem::take(&mut self.clock);
        self.clock = clock(&self.look.settings.time_format, host);
        before != self.clock && self.open.is_none()
    }

    /// How long the clock will be right.
    pub fn clock_due(&self) -> Option<Duration> {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        let passed = Duration::from_nanos(now.ok()?.subsec_nanos().into());
        // The system can take a moment to call it the next second.
        let due = Duration::from_millis(1010) - passed;
        (!self.look.settings.time_format.is_empty()).then_some(due)
    }

    /// Where the clock is, if what it says now takes the place of what it said before.
    pub fn clock_area(&self) -> Option<Rect> {
        let area = self.clock_area?;
        let fits = self.clock.chars().count() == area.width.into();
        (fits && self.clock.chars().all(is_plain)).then_some(area)
    }

    /// Called when a frame has reached the terminal.
    pub fn drawn(&mut self, now: Instant) {
        if let Some(open) = &mut self.open {
            open.drawn(now);
        }
    }

    /// Something else takes the screen, and nobody can read what is asked here.
    pub fn covered(&mut self) {
        if let Some(open) = &mut self.open {
            open.covered();
        }
    }

    /// Says why something could not be done, if it could not.
    pub fn failed(&mut self, why: Option<String>) {
        if let Some(why) = why {
            self.show(Dialog::Failed(why));
        }
    }

    fn show(&mut self, dialog: Dialog) {
        self.open = Some(Open::new(dialog));
    }

    // ── Keys ──

    pub fn key(&mut self, key: KeyEvent, now: Instant, seen: Seen) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return match key.code {
                KeyCode::Char('r') => self.obey(Command::Reload, now, seen),
                _ => Action::None,
            };
        }
        if let Some(open) = &mut self.open {
            // As in the other panes, alt with a letter is no answer.
            if key.modifiers.intersects(!KeyModifiers::SHIFT) {
                return Action::None;
            }
            return match open.key(key.code, now) {
                Some(answer) => self.take(answer),
                None => Action::None,
            };
        }
        if self.list.typing.is_some() {
            self.type_filter(key.code);
            return Action::None;
        }
        match self.command(key.code) {
            Some(command) => self.obey(command, now, seen),
            None => Action::None,
        }
    }

    fn type_filter(&mut self, code: KeyCode) {
        let (list, s) = (&mut self.list, &self.look.settings);
        match code {
            KeyCode::Enter => list.stop_typing(true, s),
            KeyCode::Down => {
                list.stop_typing(true, s);
                list.go(Move::Down);
            }
            KeyCode::Esc => list.stop_typing(false, s),
            KeyCode::Char(c) => list.edit(Edit::Insert(c.encode_utf8(&mut [0; 4])), s),
            KeyCode::Backspace => list.edit(Edit::Backspace, s),
            KeyCode::Delete => list.edit(Edit::Delete, s),
            KeyCode::Left => list.edit(Edit::Left, s),
            KeyCode::Right => list.edit(Edit::Right, s),
            KeyCode::Home => list.edit(Edit::Home, s),
            KeyCode::End => list.edit(Edit::End, s),
            _ => {}
        }
    }

    /// Text is for the filter while that is being typed, and means nothing elsewhere.
    pub fn paste(&mut self, text: &str) {
        self.list.edit(Edit::Insert(text), &self.look.settings);
    }

    /// Whether there is one that keys are about.
    fn has_process_in_hand(&self) -> bool {
        self.list.selected > 0 || self.list.followed.is_some_and(|k| self.list.is_detailed(k))
    }

    /// Plus and minus open and close a part of the tree then, and do not change the pace.
    fn keys_are_for_tree(&self) -> bool {
        let s = &self.look.settings;
        s.tree && s.has(Panel::Processes) && self.has_process_in_hand()
    }

    fn command(&self, code: KeyCode) -> Option<Command> {
        let s = &self.look.settings;
        let (vim, tree) = (s.vim_keys, s.tree && s.has(Panel::Processes));
        let held = self.has_process_in_hand();
        Some(match code {
            KeyCode::Char('q') => Command::Quit,
            KeyCode::Tab => Command::Go(Pane::Usage),
            KeyCode::BackTab => Command::Go(Pane::Heat),
            KeyCode::Esc | KeyCode::Char('m') => Command::Menu,
            KeyCode::F(1) | KeyCode::Char('?') => Command::Help,
            KeyCode::Char('h') if !vim => Command::Help,
            KeyCode::Char('H') if vim => Command::Help,
            KeyCode::F(2) | KeyCode::Char('o') => Command::Options,
            KeyCode::Char('1') => Command::Toggle(Panel::Cpu),
            KeyCode::Char('2') => Command::Toggle(Panel::Memory),
            KeyCode::Char('3') => Command::Toggle(Panel::Network),
            KeyCode::Char('4') => Command::Toggle(Panel::Processes),
            KeyCode::Char('0') => Command::Toggle(Panel::Card(5)),
            KeyCode::Char(c @ '5'..='9') => Command::Toggle(Panel::Card(c as u8 - b'5')),
            KeyCode::Char('p') => Command::Preset { back: false },
            KeyCode::Char('P') => Command::Preset { back: true },

            KeyCode::Left => Command::Sort { back: true },
            KeyCode::Right => Command::Sort { back: false },
            KeyCode::Char('h') => Command::Sort { back: true },
            KeyCode::Char('l') if vim => Command::Sort { back: false },
            KeyCode::Char('f' | '/') => Command::Filter,
            KeyCode::Delete => Command::ClearFilter,
            KeyCode::Char('e') => Command::Tree,
            KeyCode::Char('E') if tree => Command::AllBranches,
            KeyCode::Char('C') if tree => Command::Children,
            KeyCode::Char(' ') if tree => Command::Branch(None),
            KeyCode::Char('+' | '=') if tree && held => Command::Branch(Some(true)),
            KeyCode::Char('-') if tree && held => Command::Branch(Some(false)),
            KeyCode::Char('u') => Command::Pause,
            KeyCode::Char('F') => Command::Follow,
            KeyCode::Char('r') => Command::Reverse,
            KeyCode::Char('c') => Command::PerCore,
            KeyCode::Char('%') => Command::MemoryInBytes,
            KeyCode::Enter => Command::Detail,
            KeyCode::Char('t') => Command::Signal(libc::SIGTERM),
            KeyCode::Char('k') if !vim => Command::Signal(libc::SIGKILL),
            KeyCode::Char('K') if vim => Command::Signal(libc::SIGKILL),
            KeyCode::Char('s') => Command::Signals,
            KeyCode::Char('N') => Command::Nice,
            KeyCode::Up => Command::Move(Move::Up),
            KeyCode::Down => Command::Move(Move::Down),
            KeyCode::PageUp => Command::Move(Move::PageUp),
            KeyCode::PageDown => Command::Move(Move::PageDown),
            KeyCode::Home => Command::Move(Move::Home),
            KeyCode::End => Command::Move(Move::End),
            KeyCode::Char('k') => Command::Move(Move::Up),
            KeyCode::Char('j') if vim => Command::Move(Move::Down),
            KeyCode::Char('g') if vim => Command::Move(Move::Home),
            KeyCode::Char('G') if vim => Command::Move(Move::End),

            KeyCode::Char('+' | '=') => Command::Slower,
            KeyCode::Char('-') => Command::Faster,
            KeyCode::Char('i') => Command::Io,
            KeyCode::Char('d') => Command::Disks,
            KeyCode::Char('b') => Command::Interface { back: true },
            KeyCode::Char('n') => Command::Interface { back: false },
            KeyCode::Char('z') => Command::Zero,
            KeyCode::Char('a') => Command::ScaleAdapts,
            KeyCode::Char('y') => Command::ScaleShared,
            _ => return None,
        })
    }

    /// The panel that a command is about. It does nothing while that is not shown.
    fn panel_of(command: Command) -> Option<Panel> {
        use Command::*;
        match command {
            Filter
            | ClearFilter
            | Sort { .. }
            | Tree
            | Reverse
            | PerCore
            | MemoryInBytes
            | Pause
            | Follow
            | Move(_)
            | Detail
            | Branch(_)
            | Children
            | AllBranches
            | Signal(_)
            | Signals
            | Nice => Some(Panel::Processes),
            Io | Disks => Some(Panel::Memory),
            Interface { .. } | Zero | ScaleAdapts | ScaleShared => Some(Panel::Network),
            _ => None,
        }
    }

    fn obey(&mut self, command: Command, now: Instant, seen: Seen) -> Action {
        let s = &mut self.look.settings;
        if Monitor::panel_of(command).is_some_and(|p| !s.has(p)) {
            return Action::None;
        }
        let list = &mut self.list;
        match command {
            Command::Quit => return Action::Quit,
            Command::Go(pane) => return Action::Show(pane),
            Command::Menu => self.show(Dialog::Menu { at: 0 }),
            Command::Help => self.show(Dialog::Help { page: 0 }),
            Command::Options => self.show(Dialog::Options),
            Command::Toggle(panel) => {
                let cards = seen.view.machine.as_ref().map_or(0, |m| m.cards.len());
                if matches!(panel, Panel::Card(n) if usize::from(n) >= cards) {
                    return Action::None;
                }
                let before = s.panels.clone();
                if s.has(panel) {
                    s.panels.retain(|p| *p != panel);
                } else {
                    s.panels.push(panel);
                    s.panels.sort();
                }
                self.arrange(before, None, seen);
            }
            Command::Preset { back } => {
                let n = s.presets.len();
                let next = match (self.preset, back) {
                    (None, false) => 0,
                    (None, true) => n - 1,
                    (Some(at), false) => (at + 1) % n,
                    (Some(at), true) => (at + n - 1) % n,
                };
                let before = s.panels.clone();
                let preset = s.presets[next].clone();
                s.apply(&preset);
                self.arrange(before, Some(next), seen);
            }
            Command::Reload => {
                let (chosen, look) = (self.network.chosen.take(), Look::read());
                self.take_on(look, None);
                self.network.chosen = chosen.filter(|_| self.look.settings.interface.is_empty());
            }
            Command::Slower | Command::Faster => {
                let held = |(c, t): (Command, Instant)| {
                    c == command && now.saturating_duration_since(t) <= HELD
                };
                let held = self.last_step.is_some_and(held);
                let step = if held && s.interval_ms >= 2 * LARGE_STEP_MS {
                    LARGE_STEP_MS
                } else {
                    STEP_MS
                };
                s.interval_ms = if command == Command::Slower {
                    (s.interval_ms + step).min(86_400_000)
                } else {
                    s.interval_ms.saturating_sub(step).max(STEP_MS)
                };
                self.last_step = Some((command, now));
            }
            Command::Io => s.io_graphs = !s.io_graphs,
            Command::Disks => s.shows_disks = !s.shows_disks,
            Command::Interface { back } => self.network.step(back, s),
            Command::Zero => self.network.toggle_zero(),
            Command::ScaleAdapts => {
                s.scale_adapts = !s.scale_adapts;
                self.network.rescale(s);
            }
            Command::ScaleShared => {
                s.scale_shared = !s.scale_shared;
                self.network.rescale(s);
            }
            Command::Filter => list.start_typing(),
            Command::ClearFilter => list.clear_filter(s),
            Command::Sort { back } => {
                let at = By::ALL.iter().position(|b| b.0 == s.sort).unwrap_or(0);
                let n = By::ALL.len();
                s.sort = By::ALL[if back { at + n - 1 } else { at + 1 } % n].0;
                list.refresh(s);
            }
            Command::Tree => {
                s.tree = !s.tree;
                list.refresh(s);
            }
            Command::Reverse => {
                s.reversed = !s.reversed;
                list.refresh(s);
            }
            Command::PerCore => {
                s.per_core = !s.per_core;
                list.rescale(s.per_core, seen.view.cores.len());
                list.refresh(s);
            }
            Command::MemoryInBytes => s.memory_in_bytes = !s.memory_in_bytes,
            Command::Pause => list.set_paused(!list.paused, s),
            Command::Follow => list.follow(),
            Command::Move(to) => list.go(to),
            Command::Detail => list.toggle_detail(seen.view, s),
            Command::Branch(open) => list.set_open(open, s),
            Command::Children => list.toggle_children(s),
            Command::AllBranches => list.toggle_all(s),
            Command::Signal(signal) => {
                if let Some((target, name)) = self.in_hand() {
                    self.show(Dialog::Confirm {
                        target,
                        name,
                        signal,
                        yes: true,
                    });
                }
            }
            Command::Signals => {
                if let Some((target, name)) = self.in_hand() {
                    self.show(Dialog::Signals {
                        target,
                        name,
                        signal: None,
                    });
                }
            }
            Command::Nice => {
                if let Some((target, name)) = self.in_hand() {
                    let item = self.list.items.iter().find(|i| i.key == target);
                    let nice = item.and_then(|i| i.facts.nice).unwrap_or(0);
                    self.show(Dialog::Nice {
                        target,
                        name,
                        nice,
                        typed: String::new(),
                    });
                }
            }
            Command::Answer(answer) => return self.take(answer),
        }
        Action::None
    }

    /// Who the next signal is for: the selected process, as it was on the screen, or the
    /// one in the box. Nobody if that has ended.
    fn in_hand(&self) -> Option<(ProcKey, Arc<str>)> {
        if self.list.selected > 0 {
            return self.list.target.clone();
        }
        let d = self.list.detail.as_ref().filter(|d| !d.item.dead)?;
        Some((d.key, d.item.identity.comm.clone()))
    }

    /// Keeps a new arrangement if there is room for it.
    fn arrange(&mut self, before: Vec<Panel>, preset: Option<usize>, seen: Seen) {
        let (w, h) = layout::least(&self.look.settings, &self.contents(seen));
        let screen = sys_size();
        if screen.width < w || screen.height < h {
            self.look.settings.panels = before;
            self.show(Dialog::NoRoom);
        } else {
            self.preset = preset;
        }
    }

    /// What a dialog has led to.
    fn take(&mut self, answer: dialog::Answer) -> Action {
        use dialog::Answer;
        match answer {
            Answer::Nothing => {}
            Answer::Close => self.open = None,
            Answer::Press(code) => {
                let now = Instant::now();
                let answer = self.open.as_mut().and_then(|o| o.key(code, now));
                return answer.map_or(Action::None, |a| self.take(a));
            }
            Answer::Choose(at) => {
                if let Some(open) = &mut self.open {
                    return match open.choose(at, Instant::now()) {
                        Some(answer) => self.take(answer),
                        None => Action::None,
                    };
                }
            }
            Answer::Menu(entry) => {
                self.open = None;
                match entry {
                    dialog::Entry::Apps => return Action::Show(Pane::Usage),
                    dialog::Entry::Heat => return Action::Show(Pane::Heat),
                    dialog::Entry::Help => self.show(Dialog::Help { page: 0 }),
                    dialog::Entry::Quit => return Action::Quit,
                }
            }
            Answer::Send { target, signal } => {
                self.open = None;
                return Action::Send { target, signal };
            }
            Answer::Renice { target, nice } => {
                self.open = None;
                return Action::Renice { target, nice };
            }
        }
        Action::None
    }

    // ── The mouse ──

    /// Nothing if nothing comes of it.
    pub fn mouse(&mut self, mouse: MouseEvent, now: Instant, seen: Seen) -> Option<Action> {
        let at = Position::new(mouse.column, mouse.row);
        let up = match mouse.kind {
            MouseEventKind::ScrollUp => Some(true),
            MouseEventKind::ScrollDown => Some(false),
            _ => None,
        };
        if self.open.is_some() {
            let clicked = mouse.kind == MouseEventKind::Down(MouseButton::Left);
            let button = self.buttons.iter().rev().find(|(r, _)| r.contains(at));
            let command = match (button, up) {
                (Some((_, command)), None) if clicked => Some(*command),
                (_, Some(true)) => Some(Command::Answer(dialog::Answer::Press(KeyCode::Up))),
                (_, Some(false)) => Some(Command::Answer(dialog::Answer::Press(KeyCode::Down))),
                (None, None) if clicked => {
                    let close = self.open.as_ref().is_some_and(Open::closes_on_click);
                    close.then_some(Command::Answer(dialog::Answer::Close))
                }
                _ => None,
            };
            return command.map(|c| self.obey(c, now, seen));
        }
        let rows = self.layout.processes.map(|area| self.rows_in(area));
        if let (Some(up), Some(rows)) = (up, rows) {
            if rows.contains(at) {
                self.list.go(Move::Scroll(if up { -3 } else { 3 }));
                return Some(Action::None);
            }
            return None;
        }
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => {}
            MouseEventKind::Drag(MouseButton::Left) if self.dragging => {
                self.drag(at, rows?);
                return Some(Action::None);
            }
            MouseEventKind::Up(_) => {
                self.dragging = false;
                return None;
            }
            _ => return None,
        }
        if self.list.typing.is_some() {
            self.list.stop_typing(false, &self.look.settings);
            return Some(Action::None);
        }
        let button = self.buttons.iter().rev().find(|(r, _)| r.contains(at));
        if let Some((_, command)) = button {
            return Some(self.obey(*command, now, seen));
        }
        let Some(rows) = rows.filter(|r| r.contains(at)) else {
            self.list.select_nothing();
            return Some(Action::None);
        };
        let line = usize::from(at.y - rows.y);
        if at.x + 1 == rows.right() && self.list.rows.len() > self.list.page() {
            self.dragging = true;
            self.drag(at, rows);
        } else if line == 0 || line > self.list.page() {
            return None; // the heading, or the banner
        } else if line != self.list.selected {
            self.list.go(Move::ToLine(line));
        } else if let Some(row) = self.list.rows.get(self.list.start + line - 1) {
            // A second click opens it. On what leads to it in a tree, it opens that.
            let from = rows.x as usize + row.depth * 3;
            let branch = (from..from + 4).contains(&usize::from(at.x));
            let s = &self.look.settings;
            if s.tree && branch && row.open.is_some() {
                self.list.set_open(None, s);
            } else {
                self.list.toggle_detail(seen.view, s);
            }
        }
        Some(Action::None)
    }

    /// The part of the panel with the heading and the processes.
    fn rows_in(&self, area: Rect) -> Rect {
        let taken = if self.list.detail.is_some() {
            list::DETAIL
        } else {
            0
        };
        Rect {
            x: area.x + 1,
            y: area.y + taken + 1,
            width: area.width - 2,
            height: area.height.saturating_sub(taken + 2),
        }
    }

    fn drag(&mut self, at: Position, rows: Rect) {
        // Between the arrows at both ends.
        let from = rows.y + 1;
        let long = rows.height.saturating_sub(3).max(1);
        let share = f64::from(at.y.saturating_sub(from)) / f64::from(long);
        self.list.go(Move::ToShare(share));
    }
}

/// The screen that there is. In tests there is none, and then it is large enough.
fn sys_size() -> Rect {
    crate::screen::size().unwrap_or(Rect::new(0, 0, u16::MAX, u16::MAX))
}

/// What the clock says, or anything else that was asked for in its place.
fn clock(format: &str, host: &Host) -> String {
    let mut text = sys::clock_text(format);
    for (name, value) in [
        ("/user", sys::login as fn() -> String),
        ("/host", sys::host_name),
    ] {
        if text.contains(name) {
            text = text.replace(name, &value());
        }
    }
    if text.contains("/uptime") {
        text = text.replace("/uptime", &text::elapsed(uptime(host)));
    }
    crate::identity::clean(&text)
}

/// In seconds.
fn uptime(host: &Host) -> u64 {
    let up = SystemTime::now().duration_since(host.boot);
    up.map_or(0, |d| d.as_secs())
}

/// For settings that are not read from a file.
impl Default for Look {
    fn default() -> Self {
        let mut look = Look::plain();
        look.settings.interval_ms = INTERVAL_MS.max(look.settings.interval_ms);
        look
    }
}

impl Settings {
    fn sizes(&self) -> text::Sizes {
        text::Sizes {
            decimal: self.decimal_sizes,
            decimal_bits: self.decimal_bits,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::list::tests::proc;
    use super::*;
    use crate::heat::{self, tests::part};
    use crate::model::{Io, Link, Mount};
    use crate::sys::{Card, CardDetails, Flow, Gpu, Memory, Sensors};
    use ratatui::buffer::Buffer;

    const GB: u64 = 1 << 30;

    /// A machine with one of everything.
    fn view() -> View {
        let mut cpu = part(
            Kind::Cpu,
            "CPU",
            Some(100.0),
            &[("Core 0", 50.0), ("Core 8", 60.0)],
        );
        cpu.watts = Some(42.0);
        let mut gpu = part(Kind::Gpu, "Fast Card", Some(90.0), &[("edge", 70.0)]);
        gpu.watts = Some(7.5);
        let sensors = Sensors {
            parts: vec![cpu, gpu],
            ..Sensors::default()
        };
        let mount = |path: &str, listed| Mount {
            path: path.into(),
            listed,
            space: Some((3 * GB, 4 * GB)),
            io: Some(Io {
                read: 1e6,
                written: 2e6,
                busy: 0.25,
            }),
        };
        let link = |name: &str| Link {
            name: name.into(),
            running: true,
            address: Some("10.0.0.7".into()),
            total: Flow {
                read: 5 * GB,
                written: GB,
            },
            rate: Some((3e5, 2e4)),
        };
        let card = Card {
            name: "Fast Card".into(),
            gpu: Some(Gpu {
                busy: 0.33,
                memory: 2 * GB,
                memory_total: Some(8 * GB),
            }),
            watts_limit: Some(300.0),
            more: CardDetails::default(),
        };
        let mut procs: Vec<_> = (1..=60)
            .map(|i| {
                proc(
                    i * 10,
                    if i == 1 { 0 } else { 10 },
                    &format!("p{i:02}"),
                    0.0,
                )
            })
            .collect();
        procs[1].cpu = Some(0.5);
        View {
            cores: vec![0.5, 0.25, 0.0, 0.25],
            memory: Memory {
                total: 16 * GB,
                app: 4 * GB,
                free: 6 * GB,
                cached: 5 * GB,
                swap_used: GB,
                swap_total: 2 * GB,
                ..Memory::default()
            },
            load: [1.0, 0.5, 0.25],
            heat: heat::Memory::default().take(sensors, Instant::now()).into(),
            machine: Some(Parts {
                clock: Some(4200.0),
                mounts: vec![mount("/", true), mount("/home", true)],
                links: vec![link("eth0"), link("wlan0")],
                cards: vec![card],
            }),
            ..View::of(procs)
        }
    }

    fn host() -> Host {
        Host {
            core_ids: vec![0, 0, 8, 9],
            ..crate::app::tests::host()
        }
    }

    /// A monitor that has been on the screen for a while.
    struct Stage {
        m: Monitor,
        view: View,
        host: Host,
        now: Instant,
        size: (u16, u16),
    }

    impl Stage {
        fn new(settings: &str) -> Self {
            let mut m = Monitor::default();
            let mut look = Look::default();
            look.settings = Settings::parse(settings);
            m.take_on(look, None);
            let now = Instant::now();
            let mut s = Stage {
                m,
                view: view(),
                host: host(),
                now,
                size: (160, 45),
            };
            s.update();
            s.update();
            s
        }

        fn update(&mut self) {
            self.now += Duration::from_secs(5);
            let (view, host) = (&self.view, &self.host);
            self.m.update(Seen { view, host }, true, self.now);
            self.m.clock_moved(host);
            self.draw();
        }

        fn draw(&mut self) -> Vec<String> {
            let mut b = Buffer::empty(Rect::new(0, 0, self.size.0, self.size.1));
            let (view, host) = (&self.view, &self.host);
            super::draw(&mut b, &mut self.m, Seen { view, host });
            self.m.drawn(self.now);
            let line = |cells: &[ratatui::buffer::Cell]| cells.iter().map(|c| c.symbol()).collect();
            b.content.chunks(self.size.0.into()).map(line).collect()
        }

        fn press(&mut self, code: KeyCode) -> Action {
            self.now += Duration::from_secs(1);
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            let (view, host) = (&self.view, &self.host);
            self.m.key(key, self.now, Seen { view, host })
        }

        /// As somebody does who looks at what comes of it.
        fn keys(&mut self, keys: &str) {
            for c in keys.chars() {
                self.press(match c {
                    '↓' => KeyCode::Down,
                    '↵' => KeyCode::Enter,
                    c => KeyCode::Char(c),
                });
                self.draw();
            }
        }

        fn mouse(&mut self, kind: MouseEventKind, column: u16, row: u16) -> Option<Action> {
            let event = MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            };
            let (view, host) = (&self.view, &self.host);
            self.m.mouse(event, self.now, Seen { view, host })
        }

        /// On where this is on the screen.
        #[track_caller]
        fn click(&mut self, on: &str) -> Option<Action> {
            let lines = self.draw();
            let found = lines.iter().enumerate();
            let mut found = found.filter_map(|(y, l)| {
                let at = l.find(on)?;
                Some((l[..at].chars().count() as u16, y as u16))
            });
            let (x, y) = found.next().unwrap_or_else(|| panic!("no {on:?}"));
            self.mouse(MouseEventKind::Down(MouseButton::Left), x, y)
        }

        fn settings(&self) -> &Settings {
            &self.m.look.settings
        }
    }

    #[track_caller]
    fn has(lines: &[String], what: &str) {
        let all = lines.join("\n");
        assert!(all.contains(what), "no {what:?} in\n{all}");
    }

    #[test]
    fn every_figure_is_where_it_belongs() {
        let mut s = Stage::new("disks_filter = \"\"\nshown_boxes = \"cpu mem net proc gpu0\"");
        let lines = s.draw();
        for what in [
            "¹cpu",
            "²mem",
            "disks",
            "³net",
            "⁴proc",
            "⁵gpu",
            "4.2 GHz",
            "50°C",
            "60°C",
            "42.0W",
            "Load avg: 1.00 0.50 0.25",
            "16.0 GiB",
            "4.00─GiB",
            "10.0.0.7",
            "eth0",
            "2.00─GiB",
            "7.50W",
            "p01",
            "up 21d",
        ] {
            has(&lines, what);
        }
        // The fourth core has no sensor, and its neighbours' are not made up into one.
        let fourth = lines.iter().find(|l| l.contains("C3")).unwrap();
        let fourth = &fourth[fourth.find("C3").unwrap()..];
        assert!(
            !fourth[..fourth.find('│').unwrap()].contains('°'),
            "{fourth}"
        );
    }

    #[test]
    fn what_is_not_known_is_a_dash_and_never_zero() {
        let mut s = Stage::new("shown_boxes = \"proc\"");
        for p in &mut s.view.procs {
            (p.cpu, p.memory, p.facts.threads) = (None, None, None);
        }
        s.view.procs[1].cpu = Some(0.5); // or there would be no rates at all yet
        s.update();
        let lines = s.draw();
        let of = |name: &str| lines.iter().find(|l| l.contains(name)).unwrap();
        let unknown = of("p03");
        assert_eq!(unknown.matches('–').count(), 3, "{unknown}");
        assert!(!unknown.contains("0.0"), "{unknown}");
        assert_eq!(of("p02").matches('–').count(), 2);
    }

    #[test]
    fn it_fits_every_screen_or_says_that_it_does_not() {
        let configs = [
            "",
            "tty_mode = true\nproc_tree = true\nio_mode = true",
            "cpu_bottom = true\nmem_below_net = true\nproc_left = true\nproc_gradient = false",
            "shown_boxes = \"gpu0 mem\"\nshow_disks = false\nrounded_corners = false",
            "shown_boxes = \"net proc\"\ngraph_symbol = \"block\"\nproc_per_core = true",
        ];
        for config in configs {
            let mut s = Stage::new(config);
            s.keys("↓↓");
            for w in (1..=210).step_by(7) {
                for h in (1..=66).step_by(3) {
                    s.size = (w, h);
                    s.draw();
                    let here = Rect::new(0, 0, w, h);
                    for (button, command) in &s.m.buttons {
                        assert_eq!(here.union(*button), here, "{command:?} at {w}x{h}");
                    }
                }
            }
            for dialog in ["m", "?", "o", "t", "s", "N"] {
                s.size = (160, 45);
                s.draw();
                s.keys(dialog);
                assert!(s.m.open.is_some() || !s.settings().has(Panel::Processes));
                for (w, h) in [(1, 1), (20, 5), (50, 12), (80, 24), (79, 23), (200, 60)] {
                    s.size = (w, h);
                    s.draw();
                }
                s.m.open = None;
            }
        }
    }

    #[test]
    fn clicks_do_what_the_keys_do() {
        let mut s = Stage::new("");
        for (word, key) in [
            ("tree", 'e'),
            ("per-core", 'c'),
            ("reverse", 'r'),
            ("pause", 'u'),
            ("sync", 'y'),
            ("auto", 'a'),
            ("zero", 'z'),
            ("disks", 'd'),
        ] {
            let state = |s: &Stage| {
                let all = s.settings();
                let switches = [all.tree, all.per_core, all.reversed, all.shows_disks];
                let net = [all.scale_shared, all.scale_adapts];
                (switches, net, s.m.list.paused, s.m.network.is_zeroed())
            };
            let before = state(&s);
            assert!(s.click(word).is_some());
            let after = state(&s);
            assert_ne!(after, before, "a click on {word}");
            s.keys(&key.to_string());
            assert_eq!(state(&s), before, "{key}");
        }
        assert!(s.click("menu").is_some());
        assert!(matches!(
            s.m.open.as_ref().map(|o| &o.dialog),
            Some(Dialog::Menu { .. })
        ));
    }

    #[test]
    fn panels_come_and_go_by_their_numbers() {
        let mut s = Stage::new("");
        let all = s.settings().panels.clone();
        s.keys("1234");
        assert!(s.settings().panels.is_empty());
        has(&s.draw(), "No boxes shown!");
        // Without them there is nothing for these to do.
        s.keys("fr↓t");
        assert!(s.m.open.is_none() && s.m.list.typing.is_none() && !s.settings().reversed);
        s.keys("4321");
        assert_eq!(s.settings().panels, all);
        s.keys("6"); // there is only one card
        assert_eq!(s.settings().panels, all);
        s.keys("5");
        assert!(s.settings().has(Panel::Card(0)));
        s.keys("ppp");
        assert_eq!(s.m.preset, Some(2 % s.settings().presets.len()));
    }

    /// Who is asked about is who was on the selected line when that was last on the screen.
    #[test]
    fn a_signal_is_for_the_process_that_was_seen_on_the_line() {
        let mut s = Stage::new("proc_sorting = \"cpu direct\"");
        s.keys("↓");
        s.view.procs[2].cpu = Some(3.0);
        let (view, host) = (&s.view, &s.host);
        s.now += Duration::from_secs(5);
        s.m.update(Seen { view, host }, true, s.now);
        assert_eq!(s.m.list.selected_item().unwrap().key.pid, 30);
        s.press(KeyCode::Char('t')); // before it was drawn
        has(&s.draw(), "To PID: 20 (p02)");
        let hasty = KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE);
        let (view, host) = (&s.view, &s.host);
        let action = s.m.key(hasty, s.now, Seen { view, host });
        assert!(matches!(action, Action::None), "nobody has read it yet");
        match s.press(KeyCode::Char('y')) {
            Action::Send { target, signal } => assert_eq!((target.pid, signal), (20, 15)),
            _ => panic!("no signal"),
        }
        assert!(s.m.open.is_none());
        // With nobody selected there is nobody to send it to.
        s.m.list.select_nothing();
        s.draw();
        s.keys("tsN");
        assert!(s.m.open.is_none());
    }

    #[test]
    fn a_click_selects_a_row_and_a_second_one_opens_it() {
        let mut s = Stage::new("");
        s.click("p05");
        s.draw();
        assert_eq!(s.m.list.selected_item().unwrap().key.pid, 50);
        s.click("p05");
        has(&s.draw(), "Status:");
        assert_eq!(s.m.list.detail.as_ref().unwrap().key.pid, 50);
        // The wheel moves what is under it, and nothing elsewhere.
        let area = s.m.layout.processes.unwrap();
        let (x, y) = (area.x + 5, area.bottom() - 3);
        s.m.list.follow();
        let wheel = s.mouse(MouseEventKind::ScrollDown, x, y);
        assert!(wheel.is_some() && s.m.list.start > 0);
        assert!(s.mouse(MouseEventKind::ScrollDown, 1, 1).is_none());
        // Moving without a button is nothing to draw for.
        assert!(s.mouse(MouseEventKind::Moved, x, y).is_none());
    }

    #[test]
    fn the_scroll_bar_can_be_dragged_to_both_ends() {
        let mut s = Stage::new("shown_boxes = \"proc\"");
        let area = s.m.layout.processes.unwrap();
        let (x, top, bottom) = (area.right() - 2, area.y + 2, area.bottom() - 2);
        s.mouse(MouseEventKind::Down(MouseButton::Left), x, bottom);
        assert_eq!(s.m.list.start, 60 - s.m.list.page());
        // The pointer may leave it meanwhile.
        s.mouse(MouseEventKind::Drag(MouseButton::Left), 0, top);
        assert_eq!(s.m.list.start, 0);
        s.mouse(MouseEventKind::Up(MouseButton::Left), 0, top);
        let after = s.mouse(MouseEventKind::Drag(MouseButton::Left), x, bottom);
        assert!(after.is_none() && s.m.list.start == 0);
    }

    #[test]
    fn graphs_get_one_value_for_every_interval() {
        let mut s = Stage::new("update_ms = 2000");
        let count = |s: &Stage| {
            let known = |i: &usize| s.m.past.cpu.pair(*i, false).is_some();
            (0..).take_while(known).count()
        };
        let before = count(&s);
        for ms in [100, 500, 1000] {
            s.now += Duration::from_millis(ms);
            let (view, host) = (&s.view, &s.host);
            s.m.update(Seen { view, host }, true, s.now);
        }
        assert_eq!(count(&s), before, "too soon for another");
        s.now += Duration::from_millis(395); // a little early is on time
        let (view, host) = (&s.view, &s.host);
        s.m.update(Seen { view, host }, true, s.now);
        assert_eq!(count(&s), before + 1);
    }

    #[test]
    fn it_asks_for_no_more_than_it_shows() {
        let mut s = Stage::new("update_ms = 1500");
        let pace = s.m.pace();
        assert_eq!(pace.ms, 1500);
        assert!(pace.wants.machine && !pace.wants.apps && !pace.wants.cards);
        s.keys("5");
        assert!(s.m.pace().wants.cards);
        for (key, ms) in [('+', 1600), ('-', 1500), ('-', 1400)] {
            s.keys(&key.to_string());
            assert_eq!(s.m.pace().ms, ms);
        }
        // What was said on the command line counts for more than the settings.
        s.m.take_on(Look::default(), Some(700));
        assert_eq!(s.m.pace().ms, 700);
    }

    #[test]
    fn the_clock_alone_is_drawn_as_it_is_with_all_the_rest() {
        let mut s = Stage::new("clock_format = \"%H:%M:%S\"");
        let area = s.m.clock_area().unwrap();
        assert_eq!((area.width, area.height), (8, 1));
        let (view, host) = (&s.view, &s.host);
        let mut all = Buffer::empty(Rect::new(0, 0, 160, 45));
        super::draw(&mut all, &mut s.m, Seen { view, host });
        let mut part = Buffer::empty(area);
        draw_clock(&mut part, &s.m);
        for at in area.positions() {
            assert_eq!(part[at], all[at]);
        }
        // A longer one needs another gap in the line.
        s.m.clock.push('!');
        assert_eq!(s.m.clock_area(), None);
        let none = Stage::new("clock_format = \"\"");
        assert_eq!((none.m.clock_area(), none.m.clock_due()), (None, None));
    }
}
