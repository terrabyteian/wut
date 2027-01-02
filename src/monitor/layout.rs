//! Where everything goes: the proportions are those of btop.

use ratatui::layout::Rect;

use crate::settings::{Panel, Settings};

/// What the arrangement depends on besides the settings and the room there is.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Contents {
    pub cores: usize,
    /// Lines that each graphics card has something to say on, in a panel of its own.
    pub cards: Vec<u16>,
    /// Whether the processor's are known.
    pub temperatures: bool,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Layout {
    pub cpu: Option<Cpu>,
    /// The number of each card, its panel, and the box for its figures in that.
    pub cards: Vec<(usize, Rect, Rect)>,
    pub memory: Option<Memory>,
    pub network: Option<Network>,
    pub processes: Option<Rect>,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Cpu {
    pub area: Rect,
    /// The box for the cores.
    pub cores: Rect,
    pub columns: u16,
    pub size: ColumnSize,
    /// Cards with a line in that box.
    pub cards: Vec<usize>,
}

/// How much there is room for beside each core.
#[derive(Clone, Copy, Default, PartialEq, PartialOrd, Debug)]
pub enum ColumnSize {
    /// Only figures.
    #[default]
    Small,
    /// A graph, unless it has to make way for a temperature.
    Medium,
    Large,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Memory {
    pub area: Rect,
    /// Columns for memory, and for disks if those are shown.
    pub width: u16,
    pub disks: Option<u16>,
    /// How each figure is written: 3 is two lines and its whole name, 1 a single letter.
    pub size: u8,
    /// Columns for the graph or meter of a figure.
    pub meter: u16,
    /// Lines for its graph. 0 is a meter instead.
    pub graph: u16,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Network {
    pub area: Rect,
    /// The box for the figures.
    pub figures: Rect,
    /// Lines for the upper and the lower graph.
    pub graphs: (u16, u16),
}

/// The least that a panel can be read in, as (width, height).
const CPU: (u16, u16) = (60, 8);
const MEMORY: (u16, u16) = (36, 10);
const NETWORK: (u16, u16) = (36, 6);
const PROCESSES: (u16, u16) = (44, 16);
const CARD: (u16, u16) = (41, 8);
/// In percent of the screen.
const CPU_HEIGHT: u16 = 32;
const NETWORK_HEIGHT: u16 = 28;
const LEFT: u16 = 45;

fn ceil(n: u16, of: u16) -> u16 {
    n.div_ceil(of.max(1))
}

/// Half of a number goes up, as `round` does it.
fn share(n: u16, percent: u16) -> u16 {
    ((u32::from(n) * u32::from(percent) + 50) / 100) as u16
}

/// The room that these settings need.
pub fn least(s: &Settings, c: &Contents) -> (u16, u16) {
    let [cpu, memory, network, processes] =
        [Panel::Cpu, Panel::Memory, Panel::Network, Panel::Processes].map(|p| s.has(p));
    let mut width = if memory || network { MEMORY.0 } else { 0 };
    width += if processes { PROCESSES.0 } else { 0 };
    let mut height = if processes {
        PROCESSES.1
    } else {
        let m = if memory { MEMORY.1 } else { 0 };
        m + if network { NETWORK.1 } else { 0 }
    };
    if cpu {
        width = width.max(CPU.0);
        height += CPU.1;
    }
    for lines in own_panels(s, c).map(|i| c.cards[i]) {
        width = width.max(CARD.0);
        height += (lines + 4).max(CARD.1);
    }
    (width, height)
}

/// Cards that are there and have been given a panel.
fn own_panels<'a>(s: &'a Settings, c: &'a Contents) -> impl Iterator<Item = usize> + 'a {
    (0..c.cards.len()).filter(|i| s.has(Panel::Card(*i as u8)))
}

impl Layout {
    /// Nothing if `area` is less than `least`.
    pub fn of(area: Rect, s: &Settings, c: &Contents) -> Option<Self> {
        let (width, height) = least(s, c);
        if area.width < width || area.height < height {
            return None;
        }
        let (w, h) = (area.width, area.height);
        let own: Vec<usize> = own_panels(s, c).collect();
        let others = [Panel::Memory, Panel::Network, Panel::Processes];
        let others = others.iter().any(|p| s.has(*p));
        let mut out = Layout::default();

        let with_cpu: Vec<usize> = match s.cards_with_cpu {
            Some(true) => (0..c.cards.len()).collect(),
            Some(false) => Vec::new(),
            None => (0..c.cards.len()).filter(|i| !own.contains(i)).collect(),
        };
        let mut cpu_height = 0;
        if s.has(Panel::Cpu) {
            let lines = with_cpu.len() as u16;
            let least_of_own: u16 = own.iter().map(|i| c.cards[*i] + 4).sum();
            cpu_height = if own.is_empty() && !others {
                h
            } else if !others {
                h.saturating_sub(least_of_own + lines).max(CPU.1)
            } else {
                let n = own.len() as u16;
                let percent = CPU_HEIGHT / (n + 1) + if n > 0 { 5 } else { 0 };
                ceil(h * percent, 100).max(CPU.1)
            };
            let base = cpu_height;
            let taken = if others { 0 } else { least_of_own };
            if cpu_height + taken + lines <= h {
                cpu_height += lines;
            }
            let y = if s.cpu_at_bottom { h - cpu_height } else { 0 };
            let area = Rect::new(0, y, w, cpu_height);
            out.cpu = Some(cpu(area, base, c, s, with_cpu));
        }

        let top = if s.cpu_at_bottom { 0 } else { cpu_height };
        let mut cards_height = 0;
        for (at, &i) in own.iter().enumerate() {
            let figures = c.cards[i] + 2;
            let (left, n) = ((own.len() - at) as u16, own.len() as u16);
            let rest = h.saturating_sub(cards_height);
            let mut height = match (s.has(Panel::Cpu), others) {
                (true, false) if left == 1 => rest.saturating_sub(cpu_height),
                (true, false) => CARD.1,
                (true, true) => cpu_height,
                (false, false) if at == 0 => rest / left + rest % left,
                (false, false) => rest / left,
                (false, true) => ceil(h * CPU_HEIGHT / n, 100).max(CARD.1),
            };
            // The last line would be left over.
            height += u16::from(height + cpu_height + 1 == h);
            // Never into what the other panels cannot do without.
            let others: u16 = own[at + 1..].iter().map(|i| c.cards[*i] + 4).sum();
            let below = least_below(s) + others;
            let most = h.saturating_sub(cpu_height + cards_height + below);
            height = height.min(most).max(figures + 2);
            let area = Rect::new(0, top + cards_height, w, height);
            let width = (w / 2).clamp(CARD.0, 65).min(w - 2);
            let inside = Rect::new(
                w - width - 1,
                area.y + ceil(height - 2 - figures, 2) + 1,
                width,
                figures,
            );
            out.cards.push((i, area, inside));
            cards_height += height;
        }

        let rest = h.saturating_sub(cpu_height + cards_height);
        let top = top + cards_height;
        let (memory, network) = (s.has(Panel::Memory), s.has(Panel::Network));
        let processes = s.has(Panel::Processes);
        let left = if processes { share(w, LEFT) } else { w };
        let x = if s.processes_left && processes {
            w - left
        } else {
            0
        };
        let network_height = match (memory, network) {
            (_, false) => 0,
            (false, true) => rest,
            (true, true) => {
                let fewer = if own.is_empty() || !s.has(Panel::Cpu) {
                    4
                } else {
                    5
                };
                // What is left over by rounding goes to the network.
                let others = h * (100 - NETWORK_HEIGHT * 4 / fewer) / 100;
                let memory = others.saturating_sub(cpu_height + cards_height);
                // Less than this and there is nothing in them.
                rest - memory.clamp(5, rest.saturating_sub(5).max(5))
            }
        };
        let memory_height = if memory { rest - network_height } else { 0 };
        let below = s.memory_below_network && network;
        if memory {
            let y = top + if below { network_height } else { 0 };
            out.memory = Some(Memory::of(Rect::new(x, y, left, memory_height), s));
        }
        if network {
            let y = top + if below { 0 } else { memory_height };
            out.network = Some(Network::of(Rect::new(x, y, left, network_height)));
        }
        if processes {
            let taken = if memory || network { left } else { 0 };
            let x = if s.processes_left { 0 } else { taken };
            out.processes = Some(Rect::new(x, top, w - taken, rest));
        }
        Some(out)
    }
}

/// Lines that the panels under those of the cards need.
fn least_below(s: &Settings) -> u16 {
    if s.has(Panel::Processes) {
        return PROCESSES.1;
    }
    let of = |panel, least: (u16, u16)| if s.has(panel) { least.1 } else { 0 };
    of(Panel::Memory, MEMORY) + of(Panel::Network, NETWORK)
}

/// `base` is its height without the lines for cards.
fn cpu(area: Rect, base: u16, c: &Contents, s: &Settings, cards: Vec<usize>) -> Cpu {
    let lines = area.height - base;
    let cores = c.cores.max(1) as u16;
    let heat = c.temperatures && s.shows_temperatures;
    let wider = |by: u16| if heat { by } else { 0 };
    let room = area.width - area.width / 3;
    let mut columns = ceil(cores + 1, base.saturating_sub(5)).max(2);
    let (size, width) = if columns * (21 + wider(12)) < room {
        let width = (21 + wider(12)) * columns - (columns - 1);
        (ColumnSize::Large, width.max(29))
    } else if columns * (15 + wider(6)) < room {
        let width = (15 + wider(6)) * columns - (columns - 1);
        (ColumnSize::Medium, width)
    } else {
        columns = columns.min(room / (8 + wider(6)));
        (ColumnSize::Small, (8 + wider(6)) * columns + 1)
    };
    let height = (ceil(cores, columns) + 4 + lines).min(area.height - 2);
    let y = area.y + ceil(area.height - 2, 2) + 1 - ceil(height, 2);
    Cpu {
        cores: Rect::new(area.right() - width - 1, y, width, height),
        area,
        columns,
        size,
        cards,
    }
}

impl Memory {
    fn of(area: Rect, s: &Settings) -> Self {
        let Rect { width, height, .. } = area;
        let (mut own, mut disks) = (width - 1, None);
        if s.shows_disks {
            own = ceil(width - 3, 2);
            own += own % 2;
            disks = Some(width - own - 2);
        }
        let with_swap = s.shows_swap && !s.swap_is_disk;
        let items = if with_swap { 6 } else { 4 };
        let heads = if with_swap { 2 } else { 1 };
        let size = match () {
            _ if height > heads + 1 + 2 * items => 3,
            _ if own > 25 => 2,
            _ => 1,
        };
        let mut meter = own.saturating_sub(if size > 2 { 7 } else { 17 });
        if size == 1 {
            meter += 6;
        }
        let mut graph = 0;
        if s.memory_graphs {
            let named = if size == 3 { 2 } else { 1 } * items;
            let rest = f64::from(height) - f64::from(heads) - f64::from(named);
            graph = (rest / f64::from(items)).round().max(1.0) as u16;
            if graph > 1 {
                meter += 6;
            }
        }
        Memory {
            area,
            width: own,
            disks,
            size,
            meter,
            graph,
        }
    }
}

impl Network {
    fn of(area: Rect) -> Self {
        let inside = area.height - 2;
        let width = if area.width > 45 { 27 } else { 19 };
        let height = if area.height > 10 { 9 } else { inside };
        let y = area.y + inside / 2 + 1 - height / 2;
        let lower = ceil(inside, 2);
        Network {
            figures: Rect::new(area.right() - width - 1, y, width, height),
            graphs: (inside - lower, lower),
            area,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contents() -> Contents {
        Contents {
            cores: 32,
            cards: vec![8, 2],
            temperatures: true,
        }
    }

    fn at(w: u16, h: u16, s: &Settings) -> Layout {
        Layout::of(Rect::new(0, 0, w, h), s, &contents()).unwrap()
    }

    /// Measured on btop 1.4.8, on a machine with 32 threads and two cards.
    #[test]
    fn it_is_arranged_like_btop() {
        let s = Settings::parse("");
        let l = at(160, 45, &s);
        let cpu = l.cpu.unwrap();
        assert_eq!(cpu.area, Rect::new(0, 0, 160, 17));
        assert_eq!(cpu.cores, Rect::new(78, 2, 81, 14));
        assert_eq!((cpu.columns, cpu.size), (4, ColumnSize::Medium));
        let memory = l.memory.unwrap();
        assert_eq!(memory.area, Rect::new(0, 17, 72, 15));
        assert_eq!((memory.width, memory.disks), (36, Some(34)));
        let network = l.network.unwrap();
        assert_eq!(network.area, Rect::new(0, 32, 72, 13));
        assert_eq!(network.figures, Rect::new(44, 34, 27, 9));
        assert_eq!(l.processes, Some(Rect::new(72, 17, 88, 28)));

        let l = at(80, 24, &s);
        let cpu = l.cpu.unwrap();
        assert_eq!(cpu.area, Rect::new(0, 0, 80, 10));
        assert_eq!(cpu.cores, Rect::new(36, 1, 43, 8));
        assert_eq!((cpu.columns, cpu.size), (3, ColumnSize::Small));
        assert_eq!(l.memory.unwrap().area, Rect::new(0, 10, 36, 7));
        let network = l.network.unwrap();
        assert_eq!(network.area, Rect::new(0, 17, 36, 7));
        assert_eq!(network.figures, Rect::new(16, 18, 19, 5));
        assert_eq!(l.processes, Some(Rect::new(36, 10, 44, 14)));

        let l = at(200, 56, &s);
        let cpu = l.cpu.unwrap();
        assert_eq!(cpu.area, Rect::new(0, 0, 200, 20));
        assert_eq!(cpu.cores, Rect::new(102, 1, 97, 17));
        assert_eq!(l.memory.unwrap().area, Rect::new(0, 20, 90, 20));
        assert_eq!(l.network.unwrap().area, Rect::new(0, 40, 90, 16));
        assert_eq!(l.processes, Some(Rect::new(90, 20, 110, 36)));

        let s = Settings::parse("shown_boxes = \"cpu gpu0 mem net proc\"");
        let l = at(160, 45, &s);
        let cpu = l.cpu.unwrap();
        assert_eq!(cpu.area, Rect::new(0, 0, 160, 11));
        assert_eq!(cpu.cores, Rect::new(60, 1, 99, 9));
        let (area, inside) = (Rect::new(0, 11, 160, 12), Rect::new(94, 12, 65, 10));
        assert_eq!(l.cards, [(0, area, inside)]);
        assert_eq!(l.memory.unwrap().area, Rect::new(0, 23, 72, 12));
        assert_eq!(l.network.unwrap().area, Rect::new(0, 35, 72, 10));
        assert_eq!(l.processes, Some(Rect::new(72, 23, 88, 22)));
    }

    /// Whatever is shown, at whatever size, the panels are on the screen, do not
    /// overlap, and leave nothing empty.
    #[test]
    fn panels_cover_the_screen_exactly() {
        let sets = [
            "cpu mem net proc",
            "cpu",
            "mem",
            "net",
            "proc",
            "cpu mem",
            "cpu net",
            "cpu proc",
            "mem net",
            "mem proc",
            "net proc",
            "cpu mem net",
            "cpu gpu0 mem net proc",
            "cpu gpu0 gpu1 mem net proc",
            "gpu0 proc",
            "gpu0 gpu1",
            "cpu gpu0",
            "gpu1 mem net",
        ];
        let places = [
            "",
            "cpu_bottom = true\nmem_below_net = true\nproc_left = true",
            "show_disks = false\nswap_disk = false\nmem_graphs = false",
            "show_gpu_info = \"On\"\ncheck_temp = false",
        ];
        for set in sets {
            for place in places {
                let s = Settings::parse(&format!("shown_boxes = \"{set}\"\n{place}"));
                let (w0, h0) = least(&s, &contents());
                let none = Layout::of(Rect::new(0, 0, w0 - 1, h0), &s, &contents());
                assert!(none.is_none());
                let more = [0, 1, 2, 3, 5, 8, 13, 21, 60, 200];
                for (w, h) in more.iter().flat_map(|w| more.map(|h| (w0 + w, h0 + h))) {
                    let l = at(w, h, &s);
                    let mut all: Vec<Rect> = l.cards.iter().map(|c| c.1).collect();
                    all.extend(l.cpu.as_ref().map(|c| c.area));
                    all.extend(l.memory.as_ref().map(|m| m.area));
                    all.extend(l.network.as_ref().map(|n| n.area));
                    all.extend(l.processes);
                    let screen = Rect::new(0, 0, w, h);
                    let apart = |(i, a): (usize, &Rect)| {
                        let others = all.iter().skip(i + 1);
                        screen.intersection(*a) == *a && !others.clone().any(|b| a.intersects(*b))
                    };
                    let covered: u32 = all.iter().map(|a| a.area()).sum();
                    let fits = all.iter().enumerate().all(apart) && covered == screen.area();
                    assert!(fits, "{set:?} {place:?} {w}x{h} {l:#?}");
                    let cpu = l.cpu.as_ref().map(|c| (c.area, c.cores));
                    let network = l.network.as_ref().map(|n| (n.area, n.figures));
                    let cards = l.cards.iter().map(|(_, a, b)| (*a, *b));
                    for (outer, inner) in cards.chain(cpu).chain(network) {
                        assert_eq!(outer.intersection(inner), inner, "{w}x{h} {l:#?}");
                    }
                }
            }
        }
    }
}
