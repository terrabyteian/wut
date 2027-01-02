//! Memory, and the disks beside it.

use ratatui::layout::Rect;

use super::{Canvas, Colors, Graph, Titles, ABOVE};
use crate::model::{Io, Mount, View};
use crate::monitor::layout::Memory;
use crate::monitor::past::Past;
use crate::monitor::{percent, Command, DrivePast, Monitor, Seen};
use crate::screen::columns;
use crate::settings::Settings;
use crate::theme::Gradient;

/// What the large graphs of disks reach up to, in bytes per second.
const FAST: f64 = 100.0 * 1024.0 * 1024.0;
/// From so many columns on there are names and not only letters.
const WIDE: u16 = 25;

pub fn draw(c: &mut Canvas, m: &Monitor, p: &Memory, seen: Seen) {
    let (s, t, area) = (&m.look.settings, c.theme, p.area);
    let titles = Titles {
        top: "mem",
        number: Some(2),
        ..Titles::default()
    };
    c.frame(area, t.memory_box, titles);
    let words = [("d", t.key), ("isks", t.title)];
    let toggle = Command::Disks;
    if let Some(width) = p.disks {
        let x = area.x + p.width;
        for (y, end) in [(area.y, "┬"), (area.bottom() - 1, "┴")] {
            c.pen(x, y).color(t.memory_box).text(end);
        }
        for y in area.y + 1..area.bottom() - 1 {
            c.pen(x, y).color(t.line).text("│");
        }
        c.button((x + 2, area.y), t.memory_box, ABOVE, &words, true, toggle);
        let words = [("i", t.key), ("o", t.title)];
        let at = (area.right() - 6, area.y);
        c.button(at, t.memory_box, ABOVE, &words, s.io_graphs, Command::Io);
        memory(c, m, p, seen.view); // its lines end at the divider, and those of disks begin
        disks(
            c,
            m,
            Rect::new(x, area.y + 1, width, area.height - 2),
            seen.view,
        );
    } else {
        let at = (area.right() - 9, area.y);
        c.button(at, t.memory_box, ABOVE, &words, false, toggle);
        memory(c, m, p, seen.view);
    }
}

struct Figure<'a> {
    name: &'static str,
    bytes: u64,
    past: &'a Past,
    colors: &'a Gradient,
}

fn memory(c: &mut Canvas, m: &Monitor, p: &Memory, view: &View) {
    let (s, t, area) = (&m.look.settings, c.theme, p.area);
    let (sizes, v) = (s.sizes(), &view.memory);
    let figure = |name, bytes, past, colors| Figure {
        name,
        bytes,
        past,
        colors,
    };
    let past = &m.past;
    let mut figures = vec![
        figure("Used", v.used(), &past.used, &t.used),
        figure("Available", v.available(), &past.available, &t.available),
        figure("Cached", v.cached, &past.cached, &t.cached),
        figure("Free", v.free, &past.free, &t.free),
    ];
    let swap = figures.len();
    if s.shows_swap && !s.swap_is_disk && v.swap_total > 0 {
        let free = v.swap_total.saturating_sub(v.swap_used);
        figures.push(figure("Used", v.swap_used, &past.swap_used, &t.used));
        figures.push(figure("Free", free, &past.swap_free, &t.free));
    }

    let end = area.x + p.width;
    let (x, bottom) = (area.x + 2, area.bottom() - 1);
    let whole = |c: &mut Canvas, y, name: &str, bytes| {
        let mut pen = c.pen(x, y);
        pen.until(end).color(t.title).bold().text(name);
        pen.right(
            &sizes.whole(bytes),
            usize::from(end - 1).saturating_sub(pen.x.into()),
        );
    };
    whole(c, area.y + 1, "Total:", v.total);
    let mut y = area.y + 2;
    let line = |c: &mut Canvas, y| {
        if p.graph > 0 {
            let mut pen = c.pen(area.x, y);
            pen.color(t.memory_box)
                .text("├")
                .color(t.line)
                .repeat("─", p.width - 1);
            pen.color(if p.disks.is_some() {
                t.line
            } else {
                t.memory_box
            })
            .text("┤");
        }
    };
    let tall = p.graph.max(1);
    for (i, f) in figures.iter().enumerate() {
        if i == swap {
            if bottom.saturating_sub(y) < 4 {
                break;
            }
            if bottom - y > 5 {
                line(c, y);
                y += 1;
            }
            whole(c, y, "Swap:", v.swap_total);
            y += 1;
        }
        if y + 2 > bottom {
            break;
        }
        let bytes = sizes.whole(f.bytes);
        let share = f.past.last().unwrap_or(0.0);
        let g = Graph::new(s.memory_symbols, Colors::Of(f.colors));
        // On one line with the name, or below it.
        let named = p.size > 2;
        if named {
            line(c, y);
            let name = if p.width > 21 {
                f.name
            } else {
                super::cut(f.name, 5)
            };
            c.pen(x, y).until(end).text(name).text(":");
            let from = (end - 1).saturating_sub(columns(&bytes) as u16);
            let mut pen = c.pen(from, y);
            pen.until(end);
            if p.graph > 0 {
                pen.in_line(&bytes);
            } else {
                pen.text(&bytes);
            }
            y += 1;
        } else {
            let name = if p.size > 1 {
                super::cut(f.name, 5)
            } else {
                &f.name[..1]
            };
            c.pen(x, y).until(end).text(name);
        }
        let from = match (named, p.size) {
            (true, _) => area.x + if p.graph > 1 { 1 } else { 2 },
            (false, 1) => x + 1 + u16::from(p.graph < 2),
            (false, _) => x + 5 + u16::from(p.graph < 2),
        };
        let height = tall.min(bottom.saturating_sub(y));
        let width = p.meter.min(end.saturating_sub(from));
        if p.graph > 0 {
            c.graph(Rect::new(from, y, width, height), f.past, g);
        } else {
            c.pen(from, y).meter(share, width, f.colors, t.meter_bg);
        }
        if named {
            let from = if p.graph > 1 { x } else { from + width };
            c.pen(from, y).until(end).right(&format!("{share:.0}%"), 4);
        } else {
            let width = if p.size > 1 { 9 } else { 7 };
            let y = (y + tall - 1).min(bottom - 1);
            c.pen(from + p.meter, y)
                .until(end)
                .color(t.title)
                .right(&bytes, width);
        }
        y += tall;
    }
    if p.graph > 0 && y < bottom {
        line(c, y);
    }
}

/// A volume, or the swap space.
struct Disk<'a> {
    name: &'a str,
    total: u64,
    used: u64,
    io: Option<(Io, &'a DrivePast)>,
}

/// Whether the settings want to see it.
fn wanted(mount: &Mount, s: &Settings) -> bool {
    let named = s.disks.iter().any(|d| **d == *mount.path);
    (mount.listed || !s.only_listed) && (s.disks.is_empty() || named != s.disks_excluded)
}

fn list<'a>(m: &'a Monitor, view: &'a View) -> Vec<Disk<'a>> {
    let s = &m.look.settings;
    let mounts = view.machine.iter().flat_map(|m| &m.mounts);
    let mut disks: Vec<Disk> = mounts
        .filter(|m| wanted(m, s))
        .filter_map(|mount| {
            let (free, total) = mount.space.filter(|(_, total)| *total > 0)?;
            let name = mount.path.rsplit('/').find(|n| !n.is_empty());
            Some(Disk {
                name: name.unwrap_or("root"),
                total,
                used: total.saturating_sub(free),
                io: mount.io.zip(m.past.drives.get(&mount.path)),
            })
        })
        .collect();
    let v = &view.memory;
    if s.shows_swap && s.swap_is_disk && v.swap_total > 0 {
        let after_root = usize::from(disks.first().is_some_and(|d| d.name == "root"));
        disks.insert(
            after_root,
            Disk {
                name: "swap",
                total: v.swap_total,
                used: v.swap_used,
                io: None,
            },
        );
    }
    disks
}

/// `area` is from the line between memory and disks up to the edge of the panel, which
/// is one column more on each side than what it says.
fn disks(c: &mut Canvas, m: &Monitor, area: Rect, view: &View) {
    let (s, t) = (&m.look.settings, c.theme);
    let (big, width) = (area.width >= WIDE, area.width);
    let (x, right, bottom) = (area.x + 1, area.x + 1 + width, area.bottom());
    let sizes = s.sizes();
    let size = |bytes| {
        if big {
            sizes.whole(bytes)
        } else {
            sizes.short(bytes)
        }
    };
    let line = |c: &mut Canvas, y| {
        let mut pen = c.pen(area.x, y);
        pen.color(t.line)
            .text("├")
            .repeat("─", width)
            .color(t.memory_box)
            .text("┤");
    };
    // In the middle of that line. It goes by bytes, of which an arrow has three, and that
    // is where btop has it.
    let middle = |c: &mut Canvas, y, text: &str, bytes: usize| {
        let from = x + width.div_ceil(2).saturating_sub(bytes.div_ceil(2) as u16);
        c.pen(from, y).until(right).color(t.text).text(text);
    };
    let heading = |c: &mut Canvas, y, d: &Disk| {
        line(c, y);
        let name = super::cut(d.name, width.saturating_sub(8).into());
        c.pen(x + 1, y).color(t.title).bold().text(name);
        let total = size(d.total);
        let from = (right - 1).saturating_sub(columns(&total) as u16);
        c.pen(from, y).color(t.title).bold().in_line(&total);
    };
    let activity = |c: &mut Canvas, y, past: &Past, moved: &str| {
        let wide = width.saturating_sub(6);
        let g = Graph::new(s.memory_symbols, Colors::Of(&t.available));
        let mut pen = c.pen(x, y);
        pen.until(right);
        if big {
            pen.text(" IO% ");
        } else {
            pen.left(moved, 4);
        }
        pen.graph(wide, past, g, t.inactive);
    };

    let disks = list(m, view);
    let with_io = disks.iter().filter(|d| d.io.is_some()).count() as u16;
    let mut y = area.y;
    if s.io_graphs {
        let rest = area.height.saturating_sub(with_io * 2);
        let tall = (rest / with_io.max(1)).max(if s.io_graphs_combined { 1 } else { 2 });
        for d in &disks {
            let Some((io, past)) = d.io else { continue };
            if y + 1 > bottom {
                break;
            }
            heading(c, y, d);
            if big {
                let text = format!("{:.0}%", percent(d.used, d.total));
                middle(c, y, &text, text.len() - 1);
            }
            y += 1;
            if y < bottom {
                activity(c, y, &past.busy, " IO");
            }
            y += 1;
            let tall = tall.min(bottom.saturating_sub(y));
            graphs(c, m, Rect::new(x, y, width, tall), io, past);
            y += tall;
        }
    } else {
        let lines = disks.len() as u16 * 3 + if s.shows_io { with_io } else { 0 };
        let shows_free = lines < area.height + 2;
        let spaced = lines + (disks.len() as u16) < area.height + 2;
        for d in &disks {
            if y >= bottom {
                break;
            }
            heading(c, y, d);
            let io = d.io.map_or((0.0, 0.0), |(io, _)| (io.read, io.written));
            let moved = io.0 + io.1;
            let mut text = String::new();
            if moved >= 1.0 {
                if big && io.1 >= 1.0 {
                    text.push('▼');
                }
                if big && io.0 >= 1.0 {
                    text.push('▲');
                }
                text += &sizes.short(moved as u64);
                if big {
                    middle(c, y, &text, text.len());
                }
            }
            y += 1;
            if let Some((_, past)) = d.io.filter(|_| s.shows_io && y < bottom) {
                activity(c, y, &past.busy, &text);
                y += 1;
            }
            let used = percent(d.used, d.total);
            let free = d.total - d.used;
            let meters = [
                ("Used:", d.used, used, &t.used),
                ("Free:", free, 100.0 - used, &t.free),
            ];
            let n = if shows_free { 2 } else { 1 };
            for (name, bytes, share, colors) in meters.into_iter().take(n) {
                if y >= bottom {
                    break;
                }
                let mut pen = c.pen(x, y);
                pen.until(right);
                let bytes = size(bytes);
                if big {
                    pen.text(" ")
                        .text(name)
                        .right(&format!("{share:.0}%"), 4)
                        .text(" ");
                    pen.meter(share, width.saturating_sub(21), colors, t.meter_bg);
                    pen.color(t.text).right(&bytes, 9);
                } else {
                    pen.text(&name[..1]).text(" ");
                    pen.meter(share, width.saturating_sub(7), colors, t.meter_bg);
                    pen.color(t.text).right(&bytes, 5);
                }
                y += 1;
            }
            y += u16::from(shows_free && spaced);
        }
    }
    if y < bottom {
        line(c, y);
    }
}

/// What is read and written, in large.
fn graphs(c: &mut Canvas, m: &Monitor, area: Rect, io: Io, past: &DrivePast) {
    let (s, t) = (&m.look.settings, c.theme);
    let sizes = s.sizes();
    let g = |colors, down| Graph {
        down,
        floor: true,
        full: FAST,
        ..Graph::new(s.memory_symbols, Colors::Of(colors))
    };
    let amount = |mark: &str, rate: f64, none: &str| {
        if rate >= 1.0 {
            format!("{mark}{}", sizes.short(rate as u64))
        } else {
            none.into()
        }
    };
    if area.height == 0 {
        return;
    }
    if s.io_graphs_combined {
        c.graph(area, &past.both, g(&t.available, false));
        let marks = match (io.written >= 1.0, io.read >= 1.0) {
            (true, true) => "▼▲ ",
            (true, false) => "▼ ",
            _ => "▲ ",
        };
        c.pen(area.x, area.y)
            .text(&amount(marks, io.read + io.written, "RW"));
        return;
    }
    let upper = area.height.div_ceil(2);
    c.graph(
        Rect {
            height: upper,
            ..area
        },
        &past.read,
        g(&t.free, false),
    );
    let lower = Rect {
        y: area.y + upper,
        height: area.height - upper,
        ..area
    };
    c.graph(lower, &past.written, g(&t.used, true));
    c.pen(area.x, area.y).text(&amount("▲", io.read, "R"));
    if area.height > 1 {
        c.pen(area.x, area.bottom() - 1)
            .text(&amount("▼", io.written, "W"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_disks_that_are_asked_for_are_listed() {
        let mount = |path: &str, listed| Mount {
            path: path.into(),
            listed,
            space: None,
            io: None,
        };
        let all = [
            mount("/", true),
            mount("/home", true),
            mount("/mnt/a", false),
        ];
        let shown = |settings: &str| -> Vec<&str> {
            let s = Settings::parse(settings);
            let shown = all.iter().filter(|m| wanted(m, &s));
            shown.map(|m| &*m.path).collect()
        };
        assert_eq!(shown(""), ["/", "/home"]);
        assert_eq!(shown("use_fstab = false"), ["/", "/home", "/mnt/a"]);
        assert_eq!(shown("disks_filter = \"/home /mnt/a\""), ["/home"]);
        assert_eq!(shown("disks_filter = \"exclude=/home\""), ["/"]);
    }
}
