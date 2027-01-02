//! What goes over one network interface, down and up.

use ratatui::layout::Rect;

use super::{cut, Canvas, Colors, Graph, Titles, ABOVE};
use crate::monitor::layout::Network;
use crate::monitor::network::Way;
use crate::monitor::{Command, Monitor};
use crate::screen::columns;
use crate::theme::Gradient;

/// Columns for the name of an interface.
const NAME: usize = 15;

/// One of the two halves.
struct Half<'a> {
    name: &'static str,
    mark: &'static str,
    way: &'a Way,
    colors: &'a Gradient,
    full: f64,
}

pub fn draw(c: &mut Canvas, m: &Monitor, p: &Network) {
    let (s, t, area) = (&m.look.settings, c.theme, p.area);
    let titles = Titles {
        top: "net",
        number: Some(3),
        ..Titles::default()
    };
    c.frame(area, t.network_box, titles);
    let Some((name, traffic)) = m.network.shown() else {
        let x = area.x + area.width / 2;
        c.pen(x.saturating_sub(7), area.y + area.height / 2)
            .color(t.inactive)
            .text("no interfaces");
        return;
    };
    let scales = m.network.scales(s);
    let halves = [
        Half {
            name: "download",
            mark: "▼",
            way: &traffic.down,
            colors: &t.download,
            full: scales.0,
        },
        Half {
            name: "upload",
            mark: "▲",
            way: &traffic.up,
            colors: &t.upload,
            full: scales.1,
        },
    ];
    let [upper, lower] = if s.upload_on_top {
        let [down, up] = halves;
        [up, down]
    } else {
        halves
    };

    buttons(c, m, area, name, traffic.address.as_deref());
    let width = area.width.saturating_sub(p.figures.width + 2);
    let (up, down) = p.graphs;
    for (half, y, height, is_lower) in [
        (&upper, area.y + 1, up, false),
        (&lower, area.y + 1 + up, down, true),
    ] {
        let g = Graph {
            down: is_lower,
            floor: true,
            full: half.full,
            ..Graph::new(s.network_symbols, Colors::Of(half.colors))
        };
        c.graph(Rect::new(area.x + 1, y, width, height), &half.way.past, g);
        let y = if is_lower {
            area.bottom() - 2
        } else {
            area.y + 1
        };
        let full = s.sizes().short(half.full as u64);
        c.pen(area.x + 1, y).color(t.graph_text).text(&full);
    }

    let titles = Titles {
        top: upper.name,
        bottom: lower.name,
        number: None,
    };
    c.frame(p.figures, t.line, titles);
    figures(c, m, p.figures, p.figures.y + 1, &upper);
    let y = p.figures.bottom() - p.figures.height / 2;
    figures(c, m, p.figures, y, &lower);
}

/// One line, or two, or three.
fn figures(c: &mut Canvas, m: &Monitor, area: Rect, y: u16, half: &Half) {
    let sizes = m.look.settings.sizes();
    let (x, wide) = (area.x + 1, area.width >= 20);
    let bits = |rate: f64| format!("({})", sizes.bits(rate as u64));
    let now = sizes.rate(half.way.now as u64);
    let mut pen = c.pen(x, y);
    pen.until(area.right() - 1)
        .text(half.mark)
        .text(" ")
        .left(&now, 10);
    if wide {
        pen.right(&bits(half.way.now), 13);
    }
    let mut lines = Vec::new();
    if area.height >= 8 {
        lines.push(("Top:", bits(half.way.top)));
    }
    if area.height >= 6 {
        lines.push(("Total:", sizes.whole(half.way.total)));
    }
    for (y, (name, text)) in (y + 1..).zip(&lines) {
        let mut pen = c.pen(x, y);
        pen.until(area.right() - 1)
            .text(half.mark)
            .text(" ")
            .text(name);
        pen.right(
            text,
            usize::from(area.right() - 1).saturating_sub(pen.x.into()),
        );
    }
}

fn buttons(c: &mut Canvas, m: &Monitor, area: Rect, name: &str, address: Option<&str>) {
    let (s, t) = (&m.look.settings, c.theme);
    let (line, key, title) = (t.network_box, t.key, t.title);
    let name = cut(name, NAME);
    let long = columns(name) as u16;
    let (y, right) = (area.y, area.right());
    let x = right.saturating_sub(long + 9);
    let words = [("←b ", key), (name, title), (" n→", key)];
    c.gap((x, y), line, ABOVE, &words, true);
    for (x, back) in [(x + 1, true), (right - 6, false)] {
        c.buttons
            .push((Rect::new(x, y, 3, 1), Command::Interface { back }));
    }
    let x = right.saturating_sub(long + 15);
    let words = [("z", key), ("ero", title)];
    c.button(
        (x, y),
        line,
        ABOVE,
        &words,
        m.network.is_zeroed(),
        Command::Zero,
    );
    let room = area.width.saturating_sub(long + 20);
    if room > 6 {
        let x = right - long - 21;
        let words = [("a", key), ("uto", title)];
        c.button(
            (x, y),
            line,
            ABOVE,
            &words,
            s.scale_adapts,
            Command::ScaleAdapts,
        );
    }
    if room > 13 {
        let x = right - long - 27;
        let words = [("s", title), ("y", key), ("nc", title)];
        c.button(
            (x, y),
            line,
            ABOVE,
            &words,
            s.scale_shared,
            Command::ScaleShared,
        );
    }
    if let Some(address) = address {
        if usize::from(area.width.saturating_sub(long + 36)) > address.len() {
            c.gap((area.x + 8, y), line, ABOVE, &[(address, title)], true);
        }
    }
}
