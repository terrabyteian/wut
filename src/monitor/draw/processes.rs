//! The processes, and the box about one of them.

use ratatui::layout::Rect;
use ratatui::style::Color;

use super::{cut, Canvas, Colors, Graph, Pen, Titles, ABOVE, BELOW};
use crate::monitor::list::{Detail, Item, Move, Row, DETAIL};
use crate::monitor::text::{elapsed, memory_share, share, three_digits};
use crate::monitor::{Command, Monitor, Seen};
use crate::screen::columns;
use crate::settings::Settings;
use crate::sys::Flow;
use crate::theme::{at, Theme};

/// Columns for the small graph of each process.
const GRAPH: u16 = 5;

type Words<'a> = &'a [(&'a str, Color)];

/// How wide each column is. Nothing if there is no room for it.
struct Widths {
    program: usize,
    command: usize,
    threads: usize,
    user: usize,
    /// What a tree has instead of the first two.
    tree: usize,
}

impl Widths {
    fn of(width: u16, s: &Settings) -> Self {
        let width = usize::from(width);
        let user = if width < 75 { 5 } else { 10 };
        // With the blank in front of it, which is missing if it is.
        let threads = if width < 75 { 0 } else { 5 };
        let graphs = if s.process_graphs {
            0
        } else {
            usize::from(GRAPH)
        };
        let program = match width {
            71.. => 16,
            56.. => 8,
            _ => (width + 1).saturating_sub(user + threads + 33) + graphs,
        };
        let command = if width > 55 {
            (width + 1).saturating_sub(program + user + threads + 33) + graphs
        } else {
            0
        };
        Widths {
            program,
            command,
            threads: threads.saturating_sub(1),
            user,
            tree: (width + 1).saturating_sub(user + threads + 23) + graphs,
        }
    }
}

pub fn draw(c: &mut Canvas, m: &Monitor, area: Rect, seen: Seen) {
    let t = c.theme;
    let list = match &m.list.detail {
        Some(d) => {
            let above = Rect {
                height: DETAIL + 1,
                ..area
            };
            detail(c, m, d, above, seen.view.memory.total);
            Rect {
                y: area.y + DETAIL,
                height: area.height - DETAIL,
                ..area
            }
        }
        None => area,
    };
    let titles = Titles {
        top: "proc",
        number: Some(4),
        ..Titles::default()
    };
    c.frame(list, t.process_box, titles);
    if m.list.detail.is_some() {
        // It goes on above.
        let (middle, right) = (list.x + graph_width(list.width), list.right() - 1);
        for (x, end) in [(list.x, "├"), (middle, "┴"), (right, "┤")] {
            c.pen(x, list.y).color(t.process_box).text(end);
        }
    }
    above(c, m, list);
    below(c, m, list);
    heading(c, m, list);
    rows(c, m, list, seen);
}

/// Of the box about one process.
fn graph_width(width: u16) -> u16 {
    (width / 3).max(width.saturating_sub(121))
}

// ── Keys ──

fn above(c: &mut Canvas, m: &Monitor, area: Rect) {
    let (s, t) = (&m.look.settings, c.theme);
    let (line, key, title, y) = (t.process_box, t.key, t.title, area.y);
    let room = usize::from(area.width).saturating_sub(66).max(6);
    let x = area.x + 9;
    if let Some(typing) = &m.list.typing {
        // The part with the cursor in it.
        let text: Vec<char> = m.list.filter.chars().collect();
        let from = (typing.cursor + 1).saturating_sub(room);
        let mut pen = c.pen(x, y);
        pen.until(area.right() - 1).color(line).text("┐").bold();
        pen.color(key).text("f").color(title).text(" ");
        let end = pen.x + room as u16;
        for (i, letter) in text.iter().enumerate().skip(from) {
            if pen.x < end {
                let here = i == typing.cursor;
                let color = if here { t.selected_fg } else { title };
                pen.color(color)
                    .underlined_if(here)
                    .text(letter.encode_utf8(&mut [0; 4]));
            }
        }
        if typing.cursor >= text.len() {
            pen.color(title).underlined_if(true).text(" ");
        }
        pen.bold()
            .color(key)
            .text(" ↵")
            .thin()
            .color(line)
            .text("┌");
    } else if m.list.filter.is_empty() {
        c.button(
            (x, y),
            line,
            ABOVE,
            &[("f", key), ("ilter", title)],
            false,
            Command::Filter,
        );
    } else {
        let text = cut(&m.list.filter, room);
        let words = [("f ", key), (text, title), (" del", key)];
        let end = c.gap((x, y), line, ABOVE, &words, true);
        let long = columns(text) as u16 + 2;
        for (x, width, command) in [
            (x + 1, long, Command::Filter),
            (end - 4, 3, Command::ClearFilter),
        ] {
            c.buttons.push((Rect::new(x, y, width, 1), command));
        }
    }

    let sort = s.sort.name();
    let long = sort.len() as u16;
    let x = area.right().saturating_sub(long + 8);
    let all: [(u16, u16, Words, bool, Command); 4] = [
        (
            60,
            32,
            &[("pa", title), ("u", key), ("se", title)],
            m.list.paused,
            Command::Pause,
        ),
        (
            55,
            25,
            &[("per-", title), ("c", key), ("ore", title)],
            s.per_core,
            Command::PerCore,
        ),
        (
            45,
            15,
            &[("r", key), ("everse", title)],
            s.reversed,
            Command::Reverse,
        ),
        (35, 6, &[("tre", title), ("e", key)], s.tree, Command::Tree),
    ];
    for (least, left, words, on, command) in all {
        if area.width > least + long {
            c.button((x - left, y), line, ABOVE, words, on, command);
        }
    }
    c.gap(
        (x, y),
        line,
        ABOVE,
        &[("← ", key), (sort, title), (" →", key)],
        true,
    );
    for (x, back) in [(x + 1, true), (x + long + 3, false)] {
        c.buttons
            .push((Rect::new(x, y, 2, 1), Command::Sort { back }));
    }
}

fn below(c: &mut Canvas, m: &Monitor, area: Rect) {
    let (s, t, list) = (&m.look.settings, c.theme, &m.list);
    let (line, y) = (t.process_box, area.bottom() - 1);
    let selected = list.selected > 0;
    let on = |is: bool| if is { t.key } else { t.inactive };
    // Going up leads out of the box about the one that is followed.
    let leaves = list.followed.is_some_and(|k| list.is_detailed(k));
    let words = [
        ("↑", on(selected || leaves)),
        (" select ", t.title),
        ("↓", on(!list.is_at_end())),
    ];
    let mut x = c.gap((area.x + 1, y), line, BELOW, &words, true);
    for (x, to) in [(area.x + 2, Move::Up), (x - 2, Move::Down)] {
        c.buttons.push((Rect::new(x, y, 1, 1), Command::Move(to)));
    }
    let key = on(selected);
    let text = if selected { t.title } else { t.inactive };
    let kill = if s.vim_keys { "K" } else { "k" };
    let all: [(u16, Words, bool, Command); 6] = [
        (0, &[("info ", text), ("↵", key)], true, Command::Detail),
        (
            60,
            &[("t", key), ("erminate", text)],
            true,
            Command::Signal(libc::SIGTERM),
        ),
        (
            55,
            &[(kill, key), ("ill", text)],
            true,
            Command::Signal(libc::SIGKILL),
        ),
        (0, &[("s", key), ("ignals", text)], true, Command::Signals),
        (0, &[("N", key), ("ice", text)], true, Command::Nice),
        (
            72,
            &[("F", key), ("ollow", text)],
            list.followed.is_some(),
            Command::Follow,
        ),
    ];
    for (least, words, bold, command) in all {
        if area.width > least {
            x = c.button(
                (x, y),
                line,
                BELOW,
                words,
                bold,
                selected.then_some(command),
            );
        }
    }
    let place = format!("{}/{}", list.position(), list.rows.len());
    let x = area.right().saturating_sub((place.len() as u16).max(9) + 3);
    c.pen(x, y)
        .color(line)
        .repeat("─", 9u16.saturating_sub(place.len() as u16));
    let x = area.right().saturating_sub(place.len() as u16 + 3);
    c.gap((x, y), line, BELOW, &[(&place, t.title)], true);
}

// ── The list ──

fn heading(c: &mut Canvas, m: &Monitor, area: Rect) {
    let (s, t) = (&m.look.settings, c.theme);
    let w = Widths::of(area.width, s);
    let mut pen = c.pen(area.x + 1, area.y + 1);
    pen.until(area.right() - 1).color(t.title).bold();
    if s.tree {
        pen.left("Tree:", w.tree).text(" ");
    } else {
        pen.right("Pid:", 8)
            .text(" ")
            .left("Program:", w.program)
            .text(" ");
        pen.left("Command:", w.command);
        if w.command > 0 {
            pen.text(" ");
        }
    }
    if w.threads > 0 {
        // Its name is longer than the numbers are.
        pen.x -= 4;
        pen.text("Threads: ");
    }
    pen.left("User:", w.user).text(" ");
    pen.right(if s.memory_in_bytes { "MemB" } else { "Mem%" }, 5)
        .text(" ");
    pen.right("Cpu%", if s.process_graphs { 10 } else { 5 });
}

fn rows(c: &mut Canvas, m: &Monitor, area: Rect, seen: Seen) {
    let (s, t, list) = (&m.look.settings, c.theme, &m.list);
    let w = Widths::of(area.width, s);
    let (page, n) = (list.page(), list.rows.len());
    let (x, right) = (area.x + 1, area.right() - 1);
    let first = area.y + 2;
    let total = seen.view.memory.total;
    let on_screen = list.rows.iter().enumerate().skip(list.start).take(page);
    for (line, (at, row)) in on_screen.enumerate() {
        let item = &list.items[row.item];
        let y = first + line as u16;
        let followed = list.followed == Some(item.key);
        let marked = if followed {
            Some((t.followed_fg, t.followed_bg))
        } else if line + 1 == list.selected {
            Some((t.selected_fg, t.selected_bg))
        } else {
            None
        };
        let far = list.selected.abs_diff(line) * 100 / page;
        let mut pen = c.pen(x, y);
        pen.until(right);
        if let Some((fg, bg)) = marked {
            pen.color(fg).on(bg).bold();
        }
        let colors = match marked {
            Some((fg, _)) => RowColors::one(fg, fg),
            None if item.dead => RowColors::one(t.inactive, t.inactive),
            None => RowColors::of(s, t, row, far, total),
        };
        let branch = s.tree.then(|| list.branch(at, w.tree));
        write(&mut pen, m, row, &w, &colors, branch.as_deref(), total);
    }

    if list.has_banner() {
        let (background, text) = match (list.paused, list.followed.is_some()) {
            (true, true) => (t.banner_bg, "Paused list and Following process"),
            (true, false) => (t.paused_bg, "Process list paused"),
            _ => (t.following_bg, "Following process"),
        };
        let mut pen = c.pen(x, area.bottom() - 2);
        pen.until(right).color(t.banner_fg).on(background).bold();
        let width = usize::from(area.width - 2);
        pen.left(&format!("{text:^width$}"), width);
    }
    if n > page {
        let long = area.height.saturating_sub(4);
        let down = (list.start as f64 * page as f64 / (n - page) as f64).round() as u16;
        let knob = first + down.min(long.saturating_sub(1));
        let x = right - 1;
        for (y, what) in [(area.y + 1, "↑"), (area.bottom() - 2, "↓"), (knob, "█")] {
            let mut pen = c.pen(x, y);
            pen.color(t.text).on(t.background);
            pen.bold().text(what);
        }
    }
}

struct RowColors {
    text: Color,
    cpu: Color,
    memory: Color,
    threads: Color,
    /// The line that the graph stands on.
    flat: Color,
}

impl RowColors {
    fn one(color: Color, flat: Color) -> Self {
        RowColors {
            text: color,
            cpu: color,
            memory: color,
            threads: color,
            flat,
        }
    }

    /// Figures by how much they are, and all of it darker the further it is from the
    /// selection: `far`, in percent of the lines there are.
    fn of(s: &Settings, t: &Theme, row: &Row, far: usize, total: u64) -> Self {
        let text = if s.process_gradient {
            at(&t.near, far as f64)
        } else {
            t.text
        };
        if !s.process_colors {
            return RowColors::one(text, t.inactive);
        }
        let color = |percent: f64| {
            let percent = percent.clamp(0.0, 100.0).round();
            let left = percent - far as f64;
            match () {
                () if !s.process_gradient => at(&t.process, percent),
                () if left >= 0.0 => at(&t.process, left),
                () => at(&t.near_color, left + 100.0),
            }
        };
        let f = &row.figures;
        RowColors {
            text,
            cpu: color(f.cpu.unwrap_or(0.0)),
            // Less than one percent is nothing yet.
            memory: color((f.memory.unwrap_or(0) * 100 / total.max(1)) as f64),
            threads: color(f64::from(f.threads.unwrap_or(0) / 3)),
            flat: t.inactive,
        }
    }
}

fn write(
    pen: &mut Pen,
    m: &Monitor,
    row: &Row,
    w: &Widths,
    colors: &RowColors,
    branch: Option<&str>,
    total: u64,
) {
    let (s, item) = (&m.look.settings, &m.list.items[row.item]);
    let id = &item.identity;
    let pid = item.key.pid.to_string();
    if let Some(branch) = branch {
        let end = pen.x + w.tree as u16;
        pen.color(colors.text)
            .text(cut(&format!("{branch}{pid}"), w.tree))
            .text(" ");
        let left = |pen: &Pen| usize::from(end.saturating_sub(pen.x));
        if left(pen) > 0 {
            let room = left(pen);
            pen.color(colors.cpu).text(cut(&id.comm, room)).text(" ");
        }
        if left(pen) > 7 {
            // The whole of it only where there is a lot of room.
            let command = if left(pen) > 40 {
                &*id.command
            } else {
                short(&id.command)
            };
            if !command.is_empty() && *command != *id.comm {
                let room = left(pen) - 3;
                pen.color(colors.text)
                    .text("(")
                    .text(cut(command, room))
                    .text(") ");
            }
        }
        pen.repeat(" ", (end + 1).saturating_sub(pen.x));
    } else {
        pen.color(colors.text).right(&pid, 8).text(" ");
        pen.color(colors.cpu).left(&id.comm, w.program).text(" ");
        if w.command > 0 {
            pen.color(colors.text)
                .left(&id.command, w.command)
                .text(" ");
        }
    }
    let f = &row.figures;
    if w.threads > 0 {
        let threads = match f.threads {
            Some(n) if n > 9999 => format!("{}K", n / 1000),
            Some(n) => n.to_string(),
            None => "–".into(),
        };
        pen.color(colors.threads)
            .right(&threads, w.threads)
            .text(" ");
    }
    pen.color(colors.text);
    if columns(&id.user) > w.user {
        pen.text(cut(&id.user, w.user - 1)).text("+");
    } else {
        pen.left(&id.user, w.user);
    }
    let memory = match f.memory {
        None => "–".into(),
        Some(bytes) if s.memory_in_bytes => s.sizes().short(bytes),
        Some(bytes) => memory_share(bytes, total),
    };
    pen.text(" ")
        .color(colors.memory)
        .right(&memory, 5)
        .text(" ");
    if s.process_graphs {
        let g = Graph::new(s.process_symbols, Colors::One(colors.cpu));
        match &item.spark {
            Some(spark) => pen.graph(GRAPH, spark, g, colors.flat),
            None => pen.graph(GRAPH, &Default::default(), g, colors.flat),
        };
        pen.text(" ");
    }
    let cpu = f.cpu.map_or("–".into(), share);
    pen.color(colors.cpu).right(&cpu, 4).text(" ");
}

// ── One of them in detail ──

/// The line at the bottom is where the list begins.
fn detail(c: &mut Canvas, m: &Monitor, d: &Detail, area: Rect, total: u64) {
    let (s, t) = (&m.look.settings, c.theme);
    let (line, key, title) = (t.process_box, t.key, t.title);
    c.frame(area, line, Titles::default());
    let graph = graph_width(area.width);
    let middle = area.x + graph;
    c.pen(middle, area.y).color(line).text("┬");
    for y in area.y + 1..area.bottom() - 1 {
        c.pen(middle, y).color(t.line).text("│");
    }

    let item = &d.item;
    let pid = item.key.pid.to_string();
    let room = usize::from(graph).saturating_sub(pid.len() + 7);
    let x = c.gap((area.x + 2, area.y), line, ABOVE, &[(&pid, title)], true);
    c.gap(
        (x, area.y),
        line,
        ABOVE,
        &[(cut(&item.identity.comm, room), title)],
        true,
    );

    // Keys are about this one as long as no other one is selected.
    let active = !item.dead && m.list.selected == 0;
    let (key, text) = if active {
        (key, title)
    } else {
        (t.inactive, t.inactive)
    };
    let kill = if s.vim_keys { "K" } else { "k" };
    let all: [(u16, Words, bool, Command); 5] = [
        (
            55,
            &[("t", key), ("erminate", text)],
            true,
            Command::Signal(libc::SIGTERM),
        ),
        (
            0,
            &[(kill, key), ("ill", text)],
            true,
            Command::Signal(libc::SIGKILL),
        ),
        (0, &[("s", key), ("ignals", text)], true, Command::Signals),
        (0, &[("N", key), ("ice", text)], true, Command::Nice),
        (
            77,
            &[("F", key), ("ollow", text)],
            m.list.followed.is_some(),
            Command::Follow,
        ),
    ];
    let mut x = middle + 2;
    for (least, words, bold, command) in all {
        if area.width > least {
            x = c.button(
                (x, area.y),
                line,
                ABOVE,
                words,
                bold,
                active.then_some(command),
            );
        }
    }
    let other = m.list.selected_item().is_some_and(|i| i.key != d.key);
    let (key, text) = if other {
        (t.inactive, t.inactive)
    } else {
        (t.key, title)
    };
    let at = (area.right() - 10, area.y);
    let words = [("hide ", text), ("↵", key)];
    c.button(
        at,
        line,
        ABOVE,
        &words,
        true,
        (!other).then_some(Command::Detail),
    );

    let g = Graph {
        floor: true,
        ..Graph::new(s.process_symbols, Colors::Of(&t.cpu))
    };
    c.graph(
        Rect::new(area.x + 1, area.y + 1, graph - 1, DETAIL - 1),
        &d.cpu,
        g,
    );
    if !item.dead {
        let cpu = item.figures.cpu.map_or("–".into(), three_digits);
        c.pen(area.x + 1, area.y + 1)
            .color(title)
            .bold()
            .right(&cpu, 4)
            .text("%");
    }
    for (y, letter) in (area.y + 3..).zip(["C", "P", "U"]) {
        c.pen(area.x + 1, y).color(title).bold().text(letter);
    }
    facts(
        c,
        m,
        d,
        Rect::new(
            middle + 2,
            area.y + 1,
            area.right() - middle - 3,
            DETAIL - 1,
        ),
        total,
    );
}

fn facts(c: &mut Canvas, m: &Monitor, d: &Detail, area: Rect, total: u64) {
    let (s, t, item) = (&m.look.settings, c.theme, &d.item);
    let sizes = s.sizes();
    let (width, right) = (usize::from(area.width), area.right());
    let unknown = || "–".to_string();
    let flow = |of: fn(&Flow) -> u64| d.flow.as_ref().map_or_else(unknown, |f| sizes.whole(of(f)));
    let state = state(item);
    let all = [
        ("Status:", state.to_string()),
        ("Elapsed:", elapsed(d.age)),
        ("IO/R:", flow(|f| f.read)),
        ("IO/W:", flow(|f| f.written)),
        (
            "Parent:",
            d.parent.as_deref().map_or_else(unknown, str::to_string),
        ),
        ("User:", item.identity.user.to_string()),
        (
            "Threads:",
            item.facts.threads.map_or_else(unknown, |n| n.to_string()),
        ),
        (
            "Nice:",
            item.facts.nice.map_or_else(unknown, |n| n.to_string()),
        ),
    ];
    let fit = (width / 10).clamp(1, all.len());
    for (i, (name, value)) in all.iter().enumerate().take(fit) {
        let (own, x) = (width / fit, area.x + (i * (width / fit)) as u16);
        c.pen(x, area.y)
            .until(right)
            .color(t.title)
            .bold()
            .center(name, own);
        let color = match (i, item.dead) {
            (0, true) => t.inactive,
            (0, _) if state == "Running" => t.misc,
            _ => t.text,
        };
        c.pen(x, area.y + 1)
            .until(right)
            .color(color)
            .center(value, own);
    }

    let third = width.div_ceil(3);
    let name = if fit > 4 { "Memory: " } else { "M:" };
    let bytes = item.figures.memory;
    let share = bytes.map(|b| b as f64 * 100.0 / total.max(1) as f64);
    let share = share.map_or_else(unknown, three_digits);
    let g = Graph {
        full: d.most_memory,
        ..Graph::new(s.process_symbols, Colors::One(t.misc))
    };
    let mut pen = c.pen(area.x, area.y + 3);
    pen.until(right).color(t.title).bold();
    pen.right(&format!("{name}{share:>4}% "), third.saturating_sub(2))
        .thin();
    pen.graph(third as u16, &d.memory, g, t.inactive);
    let bytes = bytes.map_or_else(unknown, |b| sizes.whole(b));
    pen.text(" ").color(t.title).bold().text(&bytes);

    for (y, letter) in (area.y + 4..).zip(["C", "M", "D"]) {
        c.pen(area.x, y).color(t.title).bold().text(letter);
    }
    let room = width.saturating_sub(3).max(1);
    let mut rest = &*item.identity.command;
    let mut lines = Vec::new();
    while !rest.is_empty() && lines.len() < 3 {
        // One that is wider than all the room would never come to an end.
        let first = cut(rest, room);
        if first.is_empty() {
            break;
        }
        lines.push(first);
        rest = &rest[first.len()..];
    }
    let y = area.y + 4 + u16::from(lines.len() == 1);
    for (y, line) in (y..).zip(lines) {
        c.pen(area.x + 2, y).until(right).center(line, room);
    }
}

fn state(item: &Item) -> &'static str {
    match item.facts.state {
        _ if item.dead => "Dead",
        Some('R') => "Running",
        Some('S') => "Sleeping",
        Some('D') => "Waiting",
        Some('I') => "Idle",
        Some('Z') => "Zombie",
        Some('T') => "Stopped",
        Some('t') => "Tracing",
        Some('P') => "Parked",
        Some('X' | 'x') => "Dead",
        _ => "–",
    }
}

/// The name of the program that a command starts.
fn short(command: &str) -> &str {
    let program = command.split(' ').next().unwrap_or("");
    program.rsplit('/').next().unwrap_or(program)
}
