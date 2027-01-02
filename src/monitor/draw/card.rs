//! A graphics card with a panel of its own.

use ratatui::layout::Rect;

use super::cpu::{COLD, USUAL_CARD_LIMIT};
use super::{card_part, cut, Canvas, Colors, Graph, Titles, ABOVE, BELOW};
use crate::heat::Part;
use crate::monitor::text::{temperature, three_digits};
use crate::monitor::{percent, Monitor, Seen};
use crate::screen::columns;
use crate::sys::Card;
use crate::theme::at;

/// How many lines there is something to say on.
pub fn lines(card: &Card, part: Option<&Part>) -> u16 {
    let more = &card.more;
    let memory = match card.gpu {
        Some(g) if g.memory_total.is_some() && more.memory_busy.is_some() => 5,
        Some(g) if g.memory_total.is_some() => 3,
        Some(_) => 1,
        None => 0,
    };
    let one = |is: bool| u16::from(is);
    one(card.gpu.is_some())
        + one(part.is_some_and(|p| p.watts.is_some()))
        + one(more.encoder.is_some() && more.decoder.is_some())
        + memory
}

/// `area` is the panel, and `inside` the box for the figures.
pub fn draw(c: &mut Canvas, m: &Monitor, n: usize, area: Rect, inside: Rect, seen: Seen) {
    let (s, t) = (&m.look.settings, c.theme);
    let title = format!("gpu{n}");
    let titles = Titles {
        top: &title,
        number: Some((5 + n) % 10),
        ..Titles::default()
    };
    c.frame(area, t.cpu_box, titles);
    let cards = seen.view.machine.as_ref().map(|m| &m.cards);
    let Some((card, past)) = cards.and_then(|c| c.get(n)).zip(m.past.cards.get(n)) else {
        return;
    };
    let part = card_part(seen.view, n);

    // Two halves that mirror each other, or only one.
    let (x, width) = (area.x + 1, area.width.saturating_sub(inside.width + 2));
    let height = area.height - 2;
    let upper = if s.card_mirrors_graph {
        height.div_ceil(2)
    } else {
        height
    };
    let g = Graph {
        floor: true,
        ..Graph::new(s.card_symbols, Colors::Of(&t.cpu))
    };
    c.graph(Rect::new(x, area.y + 1, width, upper), &past.busy, g);
    let lower = Graph {
        down: s.cpu_inverts_lower,
        ..g
    };
    let rest = Rect::new(x, area.y + 1 + upper, width, height - upper);
    c.graph(rest, &past.busy, lower);

    let titles = Titles {
        top: cut(&card.name, inside.width.saturating_sub(5).into()),
        ..Titles::default()
    };
    c.frame(inside, t.line, titles);
    let (left, right) = (inside.x, inside.right() - 1);
    let clock = |mhz: Option<f64>| mhz.map(|mhz| format!("{mhz:.0} MHz"));
    if let Some(clock) = clock(card.more.clock) {
        let x = right.saturating_sub(columns(&clock) as u16 + 2);
        c.gap((x, inside.y), t.line, ABOVE, &[(&clock, t.title)], true);
    }
    let mut y = inside.y + 1;

    if let Some(gpu) = card.gpu {
        let heat = part.filter(|_| s.shows_temperatures);
        let taken = if heat.is_some() { 25 } else { 12 };
        let busy = (gpu.busy * 100.0).round();
        let mut pen = c.pen(left + 1, y);
        pen.until(right).bold().text("GPU ");
        pen.meter(busy, inside.width.saturating_sub(taken), &t.cpu, t.meter_bg)
            .thin();
        pen.color(at(&t.cpu, busy)).right(&format!("{busy:.0}"), 5);
        pen.color(t.text).text("%");
        if let Some(part) = heat {
            let limit = part.limit.unwrap_or(USUAL_CARD_LIMIT);
            let g = Graph {
                full: limit,
                less: COLD,
                ..Graph::new(s.card_symbols, Colors::Of(&t.temperature))
            };
            let (degrees, unit) = temperature(part.heat.now, s.scale);
            pen.text(" ").graph(6, &past.temperature, g, t.inactive);
            pen.color(at(&t.temperature, part.heat.now * 100.0 / limit))
                .right(&degrees, 4);
            pen.color(t.text).text(unit);
        }
        y += 1;
    }

    if let Some(watts) = part.and_then(|p| p.watts) {
        let share = card.watts_limit.map_or(0.0, |limit| watts * 100.0 / limit);
        let taken = if card.more.performance_state.is_some() {
            25
        } else {
            12
        };
        let mut pen = c.pen(left + 1, y);
        pen.until(right).bold().text("PWR ");
        pen.meter(
            share,
            inside.width.saturating_sub(taken),
            &t.cached,
            t.meter_bg,
        )
        .thin();
        pen.color(at(&t.cached, share))
            .right(&three_digits(watts), 5);
        pen.color(t.text).text("W");
        if let Some(state) = card.more.performance_state {
            pen.text(" P-state: ")
                .right("P", if state > 9 { 1 } else { 2 });
            pen.color(at(&t.cached, f64::from(state)))
                .text(&state.to_string());
        }
        y += 1;
    }

    let half = inside.width / 2;
    if let Some((encoder, decoder)) = card.more.encoder.zip(card.more.decoder) {
        let mut pen = c.pen(left + 1, y);
        pen.until(right);
        for (name, busy) in [("ENC ", encoder), ("DEC ", decoder)] {
            let busy = (busy * 100.0).round();
            pen.color(t.text).bold().text(name);
            pen.meter(busy, half.saturating_sub(10), &t.cpu, t.meter_bg)
                .thin();
            pen.color(at(&t.cpu, busy)).right(&format!("{busy:.0}"), 4);
            pen.color(t.text).text("%");
            if name == "ENC " {
                pen.color(t.line).text("│");
            }
        }
        y += 1;
    }

    let Some(gpu) = card.gpu else {
        return;
    };
    let sizes = s.sizes();
    let used = sizes.whole(gpu.memory);
    let Some(total) = gpu.memory_total else {
        let mut pen = c.pen(left + 1, y);
        pen.until(right).text("VRAM usage:");
        pen.right(&used, inside.width.saturating_sub(14).into());
        return;
    };
    // Two columns: how much of its memory is in use, and how busy that is.
    let middle = left + half;
    let detailed = card.more.memory_busy.is_some();
    let below = if detailed { 4 } else { 2 };
    let share = percent(gpu.memory, total);
    let mut pen = c.pen(left, y);
    pen.color(t.line)
        .text("├")
        .repeat("─", inside.width - 2)
        .text("┤");
    c.gap((left + 2, y), t.line, ABOVE, &[("vram", t.title)], true);
    if let Some(clock) = clock(card.more.memory_clock) {
        let x = middle.saturating_sub(columns(&clock) as u16 + 2);
        c.gap((x, y), t.line, ABOVE, &[(&clock, t.title)], true);
    }
    c.pen(middle, y).color(t.line).text("┬");
    for line in y + 1..=y + below {
        c.pen(middle, line).color(t.line).text("│");
    }
    c.pen(middle, y + below + 1).color(t.line).text("┴");
    c.pen(middle + 2, y).color(t.title).text("Used:");
    let x = right.saturating_sub(used.len() as u16 + 1);
    c.pen(x, y).color(t.title).text(&used);
    let g = Graph::new(s.card_symbols, Colors::Of(&t.used));
    let area = Rect::new(middle + 2, y + 1, right.saturating_sub(middle + 2), below);
    c.graph(area, &past.memory, g);
    let mut pen = c.pen(left + 2, y + 1);
    pen.until(middle).bold().text("Total:");
    pen.right(&sizes.whole(total), half.saturating_sub(9).into());
    c.pen(middle + 2, y + 1).right(&format!("{share:.0}%"), 4);

    if let Some(busy) = card.more.memory_busy {
        let y = y + 2;
        let mut pen = c.pen(left, y);
        pen.color(t.line).text("├").repeat("─", half - 1).text("┤");
        c.pen(left + 2, y).color(t.title).text("Utilization:");
        // A little of it is always to be seen.
        let g = Graph {
            less: -4.0,
            ..Graph::new(s.card_symbols, Colors::Of(&t.free))
        };
        c.graph(
            Rect::new(left + 1, y + 1, half - 1, 2),
            &past.memory_busy,
            g,
        );
        c.pen(left + 1, y + 1)
            .right(&format!("{:.0}%", busy * 100.0), 4);
    }

    if let Some((sent, received)) = card.more.sent.zip(card.more.received) {
        let y = inside.bottom() - 1;
        for (x, end, name, rate) in [
            (left + 2, middle, "TX:", sent),
            (middle + 1, right, "RX:", received),
        ] {
            c.gap((x, y), t.line, BELOW, &[(name, t.title)], true);
            let rate = sizes.rate(rate as u64);
            let x = end.saturating_sub(rate.len() as u16 + 2);
            c.gap((x, y), t.line, BELOW, &[(&rate, t.title)], true);
        }
    }
}
