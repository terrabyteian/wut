//! The processor: its load over time, and each of its cores. Cards without a panel of
//! their own are here as well.

use ratatui::layout::Rect;

use super::{Canvas, Colors, Graph, Titles, ABOVE, BELOW};
use crate::monitor::layout::{ColumnSize, Cpu};
use crate::monitor::text::{elapsed, short_name, temperature, three_digits};
use crate::monitor::{
    card_part, core_temperatures, cpu_part, percent, uptime, Command, Monitor, Seen,
};
use crate::screen::columns;
use crate::theme::at;

/// Where graphs of temperatures begin, in °C. It never gets colder in there.
pub const COLD: f64 = 23.0;
/// What counts as the hottest if a part does not say.
const USUAL_LIMIT: f64 = 95.0;
pub const USUAL_CARD_LIMIT: f64 = 110.0;

pub fn draw(c: &mut Canvas, m: &Monitor, p: &Cpu, seen: Seen) {
    let (s, t) = (&m.look.settings, c.theme);
    let mut titles = Titles {
        number: Some(1),
        ..Titles::default()
    };
    if s.cpu_at_bottom {
        titles.bottom = "cpu";
    } else {
        titles.top = "cpu";
    }
    c.frame(p.area, t.cpu_box, titles);
    buttons(c, m, p.area);
    figures(c, m, p, seen);
    graphs(c, m, p);
    if s.shows_uptime {
        let at_top = s.cpu_single_graph || !s.cpu_inverts_lower;
        let y = if at_top {
            p.area.y + 1
        } else {
            p.area.bottom() - 2
        };
        let text = format!("up {}", elapsed(uptime(seen.host)));
        c.pen(p.area.x + 2, y).color(t.graph_text).in_line(&text);
    }
}

/// In the line with the name of the panel.
fn buttons(c: &mut Canvas, m: &Monitor, area: Rect) {
    let t = c.theme;
    let (line, key, title) = (t.cpu_box, t.key, t.title);
    let (y, ends) = if m.look.settings.cpu_at_bottom {
        (area.bottom() - 1, BELOW)
    } else {
        (area.y, ABOVE)
    };
    c.button(
        (area.x + 10, y),
        line,
        ends,
        &[("m", key), ("enu", title)],
        true,
        Command::Menu,
    );
    let preset = m.preset.map_or("reset *".into(), |n| format!("reset {n}"));
    let words = [("p", key), (preset.as_str(), title)];
    let next = Command::Preset { back: false };
    c.button((area.x + 16, y), line, ends, &words, true, next);

    if !m.clock.is_empty() {
        let text = super::cut(&m.clock, usize::from(area.width.saturating_sub(66)).max(10));
        let x = area.x + area.width / 2 - (columns(text) / 2) as u16;
        c.gap((x, y), line, ends, &[(text, title)], true);
        c.clock = Some(Rect::new(x + 1, y, columns(text) as u16, 1));
    }

    // With a process in a tree in hand, these keys open and close that.
    let taken = m.keys_are_for_tree();
    let (key, title) = if taken {
        (t.inactive, t.inactive)
    } else {
        (key, title)
    };
    let every = format!("{}ms", m.look.settings.interval_ms);
    let x = area.right().saturating_sub(every.len() as u16 + 8);
    c.gap(
        (x, y),
        line,
        ends,
        &[("- ", key), (&every, title), (" +", key)],
        true,
    );
    for (x, command) in [
        (x + 1, Command::Faster),
        (area.right() - 5, Command::Slower),
    ] {
        c.buttons.push((Rect::new(x, y, 2, 1), command));
    }
}

fn graphs(c: &mut Canvas, m: &Monitor, p: &Cpu) {
    let (s, t) = (&m.look.settings, c.theme);
    let width = p.area.width.saturating_sub(p.cores.width + 2);
    let (x, inside) = (p.area.x + 1, p.area.height - 2);
    // There are two different things to see, so it says which they are.
    let two = !s.cpu_single_graph && !p.cards.is_empty();
    let upper = if s.cpu_single_graph {
        inside
    } else {
        inside.div_ceil(2) - u16::from(two && p.area.height % 2 != 0)
    };
    let g = Graph {
        floor: true,
        ..Graph::new(s.cpu_symbols, Colors::Of(&t.cpu))
    };
    c.graph(Rect::new(x, p.area.y + 1, width, upper), &m.past.cpu, g);
    if s.cpu_single_graph {
        return;
    }
    let mut y = p.area.y + 1 + upper;
    if two {
        let mut pen = c.pen(p.area.x, y);
        pen.color(t.cpu_box).text("├").color(t.line);
        pen.repeat("─", width).text("┤");
        let x = p.area.x + ((width + 2) / 2).saturating_sub(7 + 4);
        c.pen(x, y)
            .until(p.cores.x - 1)
            .in_line("total ▲▼ gpu-totals");
        y += 1;
    }
    let g = Graph {
        down: s.cpu_inverts_lower,
        ..g
    };
    let height = (p.area.bottom() - 1).saturating_sub(y);
    if !two {
        c.graph(Rect::new(x, y, width, height), &m.past.cpu, g);
        return;
    }
    let n = p.cards.len() as u16;
    let room = width.saturating_sub(n - 1);
    let mut x = x;
    for (at, &card) in p.cards.iter().enumerate() {
        let last = at + 1 == p.cards.len();
        let own = room / n + if last { room % n } else { 0 };
        let area = Rect::new(x, y, own, height);
        if let Some(past) = m.past.cards.get(card) {
            c.graph(area, &past.busy, g);
        }
        if n > 1 {
            let name = if own > 5 { "GPU" } else { "" };
            let name = format!("{name}{card}");
            c.pen(x + 1, (area.bottom() - 1).saturating_sub(height / 2))
                .until(area.right())
                .text(&name);
        }
        x += own;
        if !last {
            for y in y..y + height {
                c.pen(x, y).color(t.line).text("│");
            }
            x += 1;
        }
    }
}

/// The box with the cores.
fn figures(c: &mut Canvas, m: &Monitor, p: &Cpu, seen: Seen) {
    let (s, t, area) = (&m.look.settings, c.theme, p.cores);
    let name = if s.cpu_name.is_empty() {
        short_name(&seen.host.chip)
    } else {
        s.cpu_name.clone()
    };
    let clock = seen.view.machine.as_ref().and_then(|m| m.clock);
    let clock = clock.filter(|_| s.shows_clock).map(|mhz| {
        if mhz < 999.5 {
            format!("{mhz:.0} MHz")
        } else {
            format!("{:.1} GHz", mhz / 1000.0)
        }
    });
    let room = area.width - if clock.is_some() { 14 } else { 5 };
    c.frame(
        area,
        t.line,
        Titles {
            top: super::cut(&name, room.into()),
            ..Titles::default()
        },
    );
    if let Some(clock) = &clock {
        let x = area.right().saturating_sub(columns(clock) as u16 + 3);
        c.gap((x, area.y), t.line, ABOVE, &[(clock, t.title)], true);
    }
    total(c, m, p, seen);
    cores(c, m, p, seen);

    let last = area.bottom() - 2 - p.cards.len() as u16;
    let [a, b, d] = seen.view.load;
    let load = format!(" {a:.2} {b:.2} {d:.2}");
    let text = "Load avg:";
    let x = (area.right() - 1).saturating_sub((text.len() + load.len()) as u16);
    if last > area.y + 1 {
        let mut pen = c.pen(x.max(area.x + 1), last);
        pen.until(area.right() - 1)
            .bold()
            .text(text)
            .thin()
            .text(&load);
    }
    for (at, &i) in p.cards.iter().enumerate() {
        card(c, m, p, last + 1 + at as u16, i, seen);
    }
}

/// The line about all of it.
fn total(c: &mut Canvas, m: &Monitor, p: &Cpu, seen: Seen) {
    let (s, t, area) = (&m.look.settings, c.theme, p.cores);
    let part = cpu_part(&seen.view.heat);
    let watts = part.and_then(|p| p.watts).filter(|_| s.shows_watts);
    let heat = part.filter(|_| s.shows_temperatures);
    let has_graph = p.size > ColumnSize::Medium || p.columns > 1;
    let mut taken = 11;
    if heat.is_some() {
        taken += if has_graph { 12 } else { 6 };
    }
    if watts.is_some() {
        taken += 6;
    }
    let busy = m.past.cpu.last().unwrap_or(0.0);
    let mut pen = c.pen(area.x + 1, area.y + 1);
    pen.until(area.right() - 1).bold().text("CPU ");
    pen.meter(busy, area.width.saturating_sub(taken), &t.cpu, t.meter_bg)
        .thin();
    pen.color(at(&t.cpu, busy)).right(&format!("{busy:.0}"), 4);
    pen.color(t.text).text("%");
    if let Some(part) = heat {
        let limit = part.limit.unwrap_or(USUAL_LIMIT);
        if has_graph {
            let g = Graph {
                full: limit,
                less: COLD,
                ..Graph::new(s.cpu_symbols, Colors::Of(&t.temperature))
            };
            pen.text(" ").graph(5, &m.past.temperature, g, t.inactive);
        }
        let (degrees, unit) = temperature(part.heat.now, s.scale);
        pen.color(at(&t.temperature, part.heat.now * 100.0 / limit))
            .right(&degrees, 4);
        pen.color(t.text).text(unit);
    }
    if let Some(watts) = watts {
        let share = watts * 100.0 / m.most_watts.max(1e-9);
        pen.color(at(&t.cached, share))
            .right(&three_digits(watts.min(999.0)), 5);
        pen.color(t.text).text("W");
    }
}

fn cores(c: &mut Canvas, m: &Monitor, p: &Cpu, seen: Seen) {
    let (s, t, area) = (&m.look.settings, c.theme, p.cores);
    let n = m.past.cores.len();
    let heat = cpu_part(&seen.view.heat).filter(|_| s.shows_temperatures);
    let limit = heat.and_then(|p| p.limit).unwrap_or(USUAL_LIMIT);
    let all: Vec<Option<f64>> = match heat.filter(|_| s.shows_core_temperatures) {
        Some(part) => core_temperatures(part, seen.host).collect(),
        None => Vec::new(),
    };
    let known = all.iter().any(Option::is_some);
    let size = p.size as u16;
    // Without temperatures of their own there is more room for the graphs.
    let wide = 5 * size
        + match (heat.is_some(), known) {
            (true, false) => (6 * size).max(6),
            (false, _) if p.columns == 1 => 8,
            _ => 0,
        };
    let digits = if size == 0 { 2 } else { 3 } + usize::from(n >= 100);
    let columns = usize::from(p.columns.max(1));
    let rows = usize::from(area.height).saturating_sub(4 + p.cards.len());
    let rows = rows.min(n.div_ceil(columns)).max(1);
    let g = Graph::new(s.cpu_symbols, Colors::Of(&t.cpu));
    for (core, past) in m.past.cores.iter().enumerate().take(rows * columns) {
        let x = area.x + 1 + area.width / p.columns.max(1) * (core / rows) as u16;
        let mut pen = c.pen(x, area.y + 2 + (core % rows) as u16);
        pen.until(area.right() - 1);
        if n < 100 {
            pen.bold().text("C").thin();
        }
        pen.left(&core.to_string(), digits);
        if wide > 0 {
            pen.graph(wide, past, g, t.inactive);
        }
        let busy = past.last().unwrap_or(0.0);
        pen.color(at(&t.cpu, busy));
        pen.right(&format!("{busy:.0}"), if size < 2 { 3 } else { 4 });
        pen.color(t.text).text("%");
        if known {
            let now = all.get(core).copied().flatten();
            if size > 1 {
                let g = Graph {
                    full: limit,
                    less: COLD,
                    ..Graph::new(s.cpu_symbols, Colors::Of(&t.temperature))
                };
                pen.text(" ");
                match m.past.core_temperatures.get(core) {
                    Some(past) => pen.graph(5, past, g, t.inactive),
                    None => pen.skip(5),
                };
            }
            match now {
                Some(now) => {
                    let (degrees, unit) = temperature(now, s.scale);
                    pen.color(at(&t.temperature, now * 100.0 / limit))
                        .right(&degrees, 4);
                    pen.color(t.text).text(unit);
                }
                None => {
                    pen.color(t.inactive).right("–", 4).text("  ");
                }
            }
        }
        pen.color(t.line).text("│");
    }
}

/// The line about a card that has no panel.
fn card(c: &mut Canvas, m: &Monitor, p: &Cpu, y: u16, i: usize, seen: Seen) {
    let (s, t, width) = (&m.look.settings, c.theme, p.cores.width);
    let cards = seen.view.machine.as_ref().map(|m| &m.cards);
    let Some((card, past)) = cards.and_then(|c| c.get(i)).zip(m.past.cards.get(i)) else {
        return;
    };
    let part = card_part(seen.view, i);
    let heat = part.filter(|_| s.shows_temperatures);
    let mut pen = c.pen(p.cores.x + 1, y);
    pen.until(p.cores.right() - 1).bold().text("GPU");
    let numbered = cards.is_some_and(|c| c.len() > 1);
    if numbered {
        pen.text(&i.to_string());
    }
    let wide = p.columns > 1;
    let of = card.gpu.and_then(|g| g.memory_total);
    // What the rest of the line leaves for the meter.
    let watts = part.is_some_and(|p| p.watts.is_some());
    let left = i32::from(width)
        - if numbered { 11 } else { 10 }
        - if heat.is_some() { 11 } else { 0 }
        - if of.is_some() { 16 } else { 5 }
        - if watts { 6 } else { 0 };
    let graph = if left < 0 { 4 } else { 5 };
    if let Some(gpu) = card.gpu {
        let busy = past.busy.last().unwrap_or(0.0);
        pen.text(" ");
        if wide {
            pen.meter(busy, left.max(0) as u16, &t.cpu, t.meter_bg);
        }
        pen.thin();
        pen.color(at(&t.cpu, busy)).right(&format!("{busy:.0}"), 3);
        pen.color(t.text).text(if wide { "%" } else { "% " });
        let sizes = s.sizes();
        if let Some(total) = of.filter(|_| wide) {
            let used = at(&t.used, percent(gpu.memory, total));
            let g = Graph::new(s.cpu_symbols, Colors::One(used));
            pen.text(" ")
                .graph(graph, &past.memory, g, t.inactive)
                .color(t.text);
        }
        pen.right(&sizes.short(gpu.memory), 5);
        if let Some(total) = of {
            pen.color(t.inactive).text("/");
            pen.color(t.text).left(&sizes.short(total), 4);
        }
    }
    if let Some(part) = heat {
        let limit = part.limit.unwrap_or(USUAL_CARD_LIMIT);
        let color = at(&t.temperature, part.heat.now * 100.0 / limit);
        pen.text(" ");
        if wide {
            let g = Graph {
                full: limit,
                less: COLD,
                ..Graph::new(s.cpu_symbols, Colors::Of(&t.temperature))
            };
            pen.graph(graph, &past.temperature, g, t.inactive);
        }
        let (degrees, unit) = temperature(part.heat.now, s.scale);
        pen.color(color).right(&degrees, 3).color(t.text).text(unit);
    }
    if let Some(watts) = part.and_then(|p| p.watts) {
        let share = card.watts_limit.map_or(0.0, |limit| watts * 100.0 / limit);
        pen.color(at(&t.cached, share))
            .right(&three_digits(watts), 5);
        pen.color(t.text).text("W");
    }
}
