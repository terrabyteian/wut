//! The usage pane, and what it shares with the temperature pane (`heat`). Top to bottom: the answer in words, the machine, then who
//! is responsible, with memory and disk ranked alongside CPU so there is no
//! need to re-sort to see them.
//!
//! Colors come from the terminal's own palette, so light and dark themes both
//! work. Green/yellow/red only ever mean "how close to a limit"; quantities
//! that have no limit use other colors.

use std::collections::VecDeque;
use std::ops::Range;
use std::time::{Instant, SystemTime};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthChar;

use crate::app::{App, Pane, Row, Sort, IDLE};
use crate::fast::Map;
use crate::format::{bytes, decimal, duration, percent};
use crate::heat::degrees;
use crate::model::{Group, Tone};
use crate::monitor;
use crate::origin::Mix;
use crate::screen::{columns, put};
use crate::sys::{Pressure, WORDS};

mod heat;
use heat::watts;

const APPS: Color = Color::Blue;
const WIRED: Color = Color::Cyan;
const COMPRESSED: Color = Color::Magenta;
const FLOW: Color = Color::Cyan;

const LABEL: usize = 9;
/// Below this width the memory and disk rankings go under the table.
const SIDE_FROM: u16 = 120;
/// Below this width, as on a phone, lines are broken and columns are left out.
const NARROW: u16 = 80;
/// From this height a screen can be tall. A phone with its keyboard up is not.
const TALL_FROM: u16 = 30;
/// What an app needs to be recognized by its name.
const NAME: usize = 18;

/// Where there is room to spare. On an ordinary terminal neither is true.
#[derive(Clone, Copy)]
struct Shape {
    narrow: bool,
    /// More height than width, a character being about twice as high as wide.
    tall: bool,
}

impl Shape {
    fn of(area: Rect) -> Self {
        Shape {
            narrow: area.width < NARROW,
            tall: area.width < SIDE_FROM
                && area.height >= TALL_FROM
                && area.height * 2 > area.width,
        }
    }
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn load_color(fraction: f64) -> Color {
    match fraction {
        f if f < 0.5 => Color::Green,
        f if f < 0.85 => Color::Yellow,
        _ => Color::Red,
    }
}

pub fn draw(f: &mut Buffer, app: &mut App) {
    let area = f.area;
    if area.is_empty() {
        return; // a terminal that has not been given a size yet
    }
    if app.pane == Pane::Monitor {
        let (view, host) = (&app.view, &app.host);
        monitor::draw(f, &mut app.monitor, monitor::Seen { view, host });
        return;
    }
    if area.width < 30 || area.height < 6 {
        "wut needs at least 30×6".render(area, f);
        return;
    }
    let inner = Rect {
        x: 1,
        width: area.width - 2,
        ..area
    };
    let row = |y: u16| Rect {
        y,
        height: 1,
        ..inner
    };
    let width = inner.width as usize;
    let shape = Shape::of(area);

    // The room for the top line does not depend on what it says: everything
    // below would jump up and down with it.
    let mut y = if shape.narrow && area.height >= 10 {
        for (i, line) in title_lines(app, width, 2).iter().enumerate() {
            put(line, row(i as u16), f);
        }
        2
    } else if shape.narrow {
        put(&title_lines(app, width, 1)[0], row(0), f);
        1
    } else {
        put(&title(app, width), row(0), f);
        1
    };
    // From some width on the second line is nearly always the empty one.
    y += u16::from(match shape.narrow {
        true => area.height >= TALL_FROM && area.width < 60,
        false => area.height >= 14,
    });

    let mut meters = meters(app, width, shape.narrow && area.height >= 36);
    if area.height < 18 && app.pane == Pane::Usage {
        meters.truncate(2);
        if area.height >= 10 {
            meters.push(digest(app, width));
        }
    } else if area.height < 10 {
        meters.truncate(2);
    }
    for m in meters {
        put(&m, row(y), f);
        y += 1;
    }
    y += u16::from(area.height >= if shape.narrow { 18 } else { 14 });

    let keys = footer(app, width, shape);
    let bottom = area.height - keys.len() as u16;
    for (i, line) in keys.iter().enumerate() {
        put(line, row(bottom + i as u16), f);
    }

    let mut table = Rect {
        y,
        height: bottom - y,
        ..inner
    };
    if app.pane == Pane::Heat {
        heat::draw_pane(f, app, table);
        if app.help {
            draw_help(f, app);
        }
        return;
    }
    // Decided before the selection takes its part, or selecting would change it.
    let below = if shape.tall && table.height >= 20 {
        table.height * 2 / 5
    } else {
        0
    };
    if app.selected.is_some() && table.height > 4 {
        // A narrow row says less, so there is more left to say here.
        let room = match shape {
            Shape { tall: false, .. } if !shape.narrow || area.height < 24 => 1,
            Shape { tall: true, narrow } if narrow => 4,
            _ => 2,
        };
        table.height -= room;
        for (i, line) in selection(app, width, room as usize).iter().enumerate() {
            put(line, row(table.bottom() + i as u16), f);
        }
    }
    let groups = &app.view.groups;
    if area.width >= SIDE_FROM {
        let side = (area.width * 3 / 10).clamp(38, 56);
        table.width -= side + 3;
        let side = Rect {
            x: table.right() + 3,
            width: side,
            ..table
        };
        draw_rankings(f, groups, side);
    } else if below > 0 {
        table.height -= below;
        let below = Rect {
            y: table.bottom() + 1,
            height: below - 1,
            ..table
        };
        draw_rankings(f, groups, below);
    } else if table.height >= 10 {
        table.height -= 2;
        for (i, what) in [Sort::Memory, Sort::Disk].into_iter().enumerate() {
            put(
                &summary(groups, width, what),
                row(table.bottom() + i as u16),
                f,
            );
        }
    }
    draw_table(f, app, table);

    if app.help {
        draw_help(f, app);
    } else if app.confirm.is_some() {
        draw_confirm(f, app, keys.len());
    }
}

/// Memory above disk, in the second column or under the table.
fn draw_rankings(f: &mut Buffer, groups: &[Group], area: Rect) {
    let disk = area.height * 2 / 5;
    let memory = Rect {
        height: area.height - disk,
        ..area
    };
    draw_ranking(f, groups, memory, Sort::Memory);
    let disk = Rect {
        y: memory.bottom(),
        height: disk,
        ..area
    };
    draw_ranking(f, groups, disk, Sort::Disk);
}

// ── Text helpers ──

/// Cuts with an ellipsis or pads with spaces to exactly `room` columns.
fn fit(s: &str, room: usize) -> String {
    let full = columns(s);
    let mut out = String::with_capacity(s.len().min(room * 4) + room);
    let mut used = full;
    if full <= room {
        out.push_str(s);
    } else {
        used = 0;
        for c in s.chars() {
            let w = c.width().unwrap_or(0);
            if used + w + 1 > room {
                break;
            }
            out.push(c);
            used += w;
        }
        if room > 0 {
            out.push('…');
            used += 1;
        }
    }
    out.extend(std::iter::repeat_n(' ', room.saturating_sub(used)));
    out
}

/// The same without the spaces.
fn cut(s: &str, room: usize) -> String {
    fit(s, room).trim_end().to_string()
}

/// Cuts in the middle: a name often ends in what makes the difference.
fn cut_inside(s: &str, room: usize) -> String {
    if columns(s) <= room {
        return s.to_string();
    }
    let head = cut(s, room.div_ceil(2));
    let mut left = room - columns(&head);
    let tail = s.char_indices().rev().take_while(|(_, c)| {
        let w = c.width().unwrap_or(0);
        let fits = w <= left;
        left = left.saturating_sub(w);
        fits
    });
    let from = tail.last().map_or(s.len(), |(at, _)| at);
    head + &s[from..]
}

/// The same, but `part` stays in sight, with as much of what is around it as there is
/// room for.
fn cut_around(s: &str, part: &Range<usize>, room: usize) -> String {
    if columns(s) <= room {
        return s.to_string();
    }
    let dots = |out: bool| if out { "…" } else { "" };
    let (mut from, mut to) = (part.start, part.end);
    let left = room.saturating_sub((from > 0) as usize + (to < s.len()) as usize);
    let middle = cut_inside(&s[from..to], left);
    if middle.len() < to - from {
        return [dots(from > 0), &middle, dots(to < s.len())].concat();
    }
    let text = |from, to| [dots(from > 0), &s[from..to], dots(to < s.len())].concat();
    loop {
        let before = s[..from].char_indices().next_back().map_or(0, |(at, _)| at);
        let after = to + s[to..].chars().next().map_or(0, char::len_utf8);
        let old = (from, to);
        if columns(&text(before, to)) <= room {
            from = before;
        }
        if columns(&text(from, after)) <= room {
            to = after;
        }
        if old == (from, to) {
            return text(from, to);
        }
    }
}

/// How paths go on after the same folders.
struct Next<'a> {
    first: &'a str,
    several: bool,
    /// One of them ends here.
    end: bool,
    /// What the names have in common, at their start and at their end.
    same: (usize, usize),
}

/// A folder of a path, and the part of its name that tells the path from the others.
type Folder<'a> = (&'a str, Option<Range<usize>>);

/// What tells each path from the others: the folders where several go on differently from
/// the same place, or where one ends and others go on.
fn differences<'a>(paths: &[&'a str]) -> Vec<Vec<Folder<'a>>> {
    let mut next: Map<Option<&str>, Next> = Map::default();
    // Each folder with the path before it, and with the path up to its end.
    let folders = |path: &'a str| {
        let mut at = 0;
        path.split('/').map(move |name| {
            let before = (at > 0).then(|| &path[..at - 1]);
            at += name.len() + 1;
            (before, name, Some(&path[..at - 1]))
        })
    };
    for path in paths {
        for (before, name, with) in folders(path).chain([(Some(*path), "", None)]) {
            let n = next.entry(before).or_insert(Next {
                first: name,
                several: false,
                end: false,
                same: (name.len(), name.len()),
            });
            n.end |= with.is_none();
            if n.first != name {
                let start = n.first.chars().zip(name.chars());
                let end = n.first.chars().rev().zip(name.chars().rev());
                let same = |(a, b): &(char, char)| a == b;
                let len = |(c, _): (char, char)| c.len_utf8();
                let start = start.take_while(same).map(len).sum();
                let end = end.take_while(same).map(len).sum();
                n.several = true;
                n.same = (n.same.0.min(start), n.same.1.min(end));
            }
        }
    }
    let tells = |(before, name, with): (_, &'a str, _)| {
        let Next { several, same, .. } = next[&before];
        let part = same.0..same.0.max(name.len() - same.1);
        // The name alone says nothing if another path has it too, but that it is there does.
        let ends = next[&with].end && next[&with].several;
        let part = several.then_some(part);
        (name, part.or(ends.then_some(0..0)))
    };
    paths
        .iter()
        .map(|p| folders(p).map(tells).collect())
        .collect()
}

/// A path in `room` columns, with an ellipsis for what is left out. What tells it from the
/// others stays, and with `more` as much of the rest as there is room for, from the end.
fn fit_path(folders: &[Folder], room: usize, more: bool) -> String {
    let text = |shown: &[bool], most: usize| {
        let mut out = String::new();
        for (i, (name, part)) in folders.iter().enumerate() {
            let gap = i > 0 && !shown[i - 1];
            if shown[i] {
                out += if i > 0 { "/" } else { "" };
                out += &cut_around(name, part.as_ref().unwrap_or(&(0..name.len())), most);
            } else if !gap {
                out += if i > 0 { "/…" } else { "…" };
            }
        }
        out
    };
    let mut shown: Vec<bool> = folders.iter().map(|f| f.1.is_some()).collect();
    for i in (0..folders.len()).rev() {
        if more && !shown[i] {
            shown[i] = true;
            shown[i] = columns(&text(&shown, room)) <= room;
        }
    }
    // Names that are too long even so get shorter together.
    let mut most = room;
    while most > 3 && columns(&text(&shown, most)) > room {
        most -= 1;
    }
    cut_inside(&text(&shown, most), room)
}

/// The first `n` paths in `room` columns each. Two of them read the same only if they are,
/// or if there is no room to tell.
fn fit_paths(paths: &[&str], n: usize, room: usize) -> Vec<String> {
    let all = differences(paths);
    let mut texts: Vec<_> = all[..n].iter().map(|p| fit_path(p, room, true)).collect();
    // The rest of one can read like what tells another: those do without it.
    let mut same: Map<String, Vec<usize>> = Map::default();
    for (i, text) in texts.iter().enumerate() {
        same.entry(text.clone()).or_default().push(i);
    }
    for who in same.values() {
        if who.iter().all(|&i| paths[i] == paths[who[0]]) {
            continue;
        }
        let few: Vec<&str> = who.iter().map(|&i| paths[i]).collect();
        for (&i, path) in who.iter().zip(differences(&few)) {
            texts[i] = fit_path(&path, room, false);
        }
    }
    texts
}

/// Eighth-block bar. Anything above zero shows at least a sliver.
fn bar(fraction: f64, width: usize) -> String {
    let eighths = (fraction.clamp(0.0, 1.0) * width as f64 * 8.0).round() as usize;
    let eighths = if fraction > 0.0 { eighths.max(1) } else { 0 };
    let mut s = "█".repeat(eighths / 8);
    if eighths % 8 > 0 {
        s.push(['▏', '▎', '▍', '▌', '▋', '▊', '▉'][eighths % 8 - 1]);
    }
    s
}

fn level(fraction: f64) -> char {
    const LEVELS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    LEVELS[((fraction.clamp(0.0, 1.0) * 8.0) as usize).min(7)]
}

/// Breaks between words, and inside those that are longer than a line.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(2); // the widest character
    let mut lines = vec![String::new()];
    let mut used = 0;
    for word in text.split(' ') {
        let w = columns(word);
        if used > 0 && used + 1 + w > width {
            lines.push(String::new());
            used = 0;
        } else if used > 0 {
            lines.last_mut().expect("starts with one").push(' ');
            used += 1;
        }
        if w <= width {
            lines.last_mut().expect("starts with one").push_str(word);
            used += w;
            continue;
        }
        for c in word.chars() {
            let w = c.width().unwrap_or(0);
            if used + w > width {
                lines.push(String::new());
                used = 0;
            }
            lines.last_mut().expect("starts with one").push(c);
            used += w;
        }
    }
    lines
}

/// The same in at most `rows` lines, with an ellipsis if that is not all of it.
fn wrap_into(text: &str, width: usize, rows: usize) -> Vec<String> {
    let mut lines = wrap(text, width);
    if lines.len() > rows {
        let rest = lines.split_off(rows.max(1) - 1).join(" ");
        lines.push(fit(&rest, width));
    }
    lines
}

fn total(spans: &[Span]) -> usize {
    spans.iter().map(|s| columns(&s.content)).sum()
}

/// Appends `right` flush with the right edge, or leaves it out if it does not fit.
fn push_right(spans: &mut Vec<Span<'static>>, right: Vec<Span<'static>>, width: usize) {
    let (l, r) = (total(spans), total(&right));
    if l + r + 2 <= width {
        spans.push(Span::raw(" ".repeat(width - l - r)));
        spans.extend(right);
    }
}

// ── Machine ──

/// The answer in words, piece by piece.
fn remarks(app: &App) -> Vec<Span<'static>> {
    let own;
    let verdict = match app.pane {
        // The monitor draws itself, and has no such line.
        Pane::Usage | Pane::Monitor => &app.view.verdict,
        Pane::Heat => {
            own = app.view.heat.verdict(&app.view.groups);
            &own
        }
    };
    let mut out = Vec::new();
    for (i, r) in verdict.iter().enumerate() {
        let mut text = r.text.clone();
        if i == 0 {
            // The first remark starts the sentence, unless it is a name.
            if let Some(rest) = text.strip_prefix("memory") {
                text = format!("Memory{rest}");
            }
        }
        out.push(match r.tone {
            Tone::Calm => Span::raw(text),
            Tone::Notice => Span::from(text).yellow().bold(),
            Tone::Alarm => Span::from(text).red().bold(),
        });
    }
    if verdict.is_empty() && app.view.verdict.is_empty() {
        out.push(Span::styled("measuring…", dim()));
    }
    out
}

/// The top line for screens where it has to be broken, in at most `rows` lines.
fn title_lines(app: &App, width: usize, rows: usize) -> Vec<Line<'static>> {
    // There may be no room on the right to say that the screen stands still.
    let badge = if app.paused {
        Span::from(" PAUSED ").reversed().yellow().bold()
    } else {
        Span::from(" wut ").reversed().bold()
    };
    let mut lines = vec![vec![badge, Span::raw(" ")]];
    let mut used = total(&lines[0]);
    let mut full = false;
    'remarks: for (i, remark) in remarks(app).into_iter().enumerate() {
        let mut gap = "";
        if i > 0 {
            // Better a break between remarks than inside one.
            if used + 3 + columns(&remark.content) > width && lines.len() < rows {
                lines.push(Vec::new());
                used = 0;
            } else {
                gap = " · ";
            }
        }
        for word in remark.content.split(' ') {
            if used + columns(gap) + columns(word) > width {
                if lines.len() == rows {
                    full = true;
                    break 'remarks;
                }
                lines.push(Vec::new());
                (used, gap) = (0, "");
            }
            let line = lines.last_mut().expect("starts with one");
            line.push(Span::styled(
                gap,
                if gap == " · " { dim() } else { remark.style },
            ));
            let word = Span::styled(fit(word, columns(word).min(width)), remark.style);
            used += columns(gap) + columns(&word.content);
            line.push(word);
            gap = " ";
        }
    }
    let last = lines.last_mut().expect("starts with one");
    if full {
        // In the place of the last character, if there is no other.
        if used == width {
            let end = last.last_mut().expect("the line is full");
            let room = columns(&end.content).saturating_sub(1);
            let mut text = fit(&end.content, room);
            if !text.ends_with('…') {
                text.push('…');
            }
            end.content = text.into();
        } else {
            last.push(Span::raw("…"));
        }
    } else if !app.paused {
        let pace = Span::styled(pace(app.interval_ms), dim());
        push_right(last, vec![pace], width);
    }
    lines.into_iter().map(Line::from).collect()
}

fn title(app: &App, width: usize) -> Line<'static> {
    let mut spans = vec![Span::from(" wut ").reversed().bold(), Span::raw("  ")];
    for (i, remark) in remarks(app).into_iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("  ·  ", dim()));
        }
        spans.push(remark);
    }
    let up = SystemTime::now()
        .duration_since(app.host.boot)
        .unwrap_or_default();
    let mut right = Vec::new();
    if app.paused {
        right.push(Span::from(" PAUSED ").reversed().yellow().bold());
    } else {
        if width >= 150 {
            right.push(Span::styled(
                format!("{} · up {} · ", app.host.chip, duration(up)),
                dim(),
            ));
        }
        if width >= 110 {
            right.push(Span::styled(
                format!("wut uses {} · ", percent(app.view.own)),
                dim(),
            ));
        }
        right.push(Span::styled(pace(app.interval_ms), dim()));
    }
    push_right(&mut spans, right, width);
    Line::from(spans)
}

/// Refreshes per second, without the endless digits of a third.
fn pace(interval_ms: u64) -> String {
    let rate = 1000.0 / interval_ms.max(1) as f64;
    format!("{}×/s", (rate * 10.0).round() / 10.0)
}

/// All but CPU and memory in one line, where there is no room for one each.
fn digest(app: &App, width: usize) -> Line<'static> {
    let v = &app.view;
    let flow = |rates: Option<(f64, f64)>| match rates {
        Some((a, b)) => format!("{}/s", decimal(a + b)),
        None => "–".into(),
    };
    let gpu = v.gpu.map(|g| format!("{:>4.0}%", g.busy * 100.0));
    let mut spans: Vec<Span> = Vec::new();
    for (name, text) in [
        ("GPU", gpu),
        ("Disk", Some(format!("{:>9}", flow(v.disk)))),
        ("Net", Some(format!("{:>9}", flow(v.net)))),
    ] {
        let Some(text) = text else { continue };
        let gap = if spans.is_empty() { "" } else { "  " };
        if total(&spans) + columns(gap) + columns(name) + columns(&text) > width {
            break;
        }
        spans.push(Span::from(format!("{gap}{name}")).bold());
        spans.push(Span::raw(text));
    }
    Line::from(spans)
}

/// One line each. With `two`, a second one takes the details that did not fit.
fn meters(app: &App, width: usize, two: bool) -> Vec<Line<'static>> {
    let v = &app.view;
    // Here the bar makes way for the figure that belongs to it.
    let compact = width < 64;
    let label = if compact { LABEL - 1 } else { LABEL };
    let digits = if compact { 3 } else { 4 };
    let before = digits + if compact { 2 } else { 3 };
    let bar_width = if width >= 118 {
        30
    } else if compact {
        let room = width.saturating_sub(label + before);
        match room.saturating_sub(2 + 18) {
            short @ 0..6 => (room - short).min(22),
            fits => fits.min(22),
        }
    } else {
        22
    };
    let gauge = before + bar_width;
    // Detail needs room for named core groups before history is worth showing.
    let spare = width.saturating_sub(label + gauge + 2 + 66 + 2);
    let history = if spare >= 20 { spare.min(60) } else { 0 };
    let detail =
        width.saturating_sub(label + gauge + 2 + if history > 0 { history + 2 } else { 0 });

    let line = |name: &str,
                gauge_spans: Vec<Span<'static>>,
                details: Vec<Vec<Span<'static>>>,
                past: Vec<Span<'static>>| {
        let mut spans = vec![Span::from(fit(name, label)).bold()];
        let over = total(&gauge_spans).saturating_sub(gauge);
        let detail = detail.saturating_sub(over);
        let pad = gauge.saturating_sub(total(&gauge_spans)) + 2;
        spans.extend(gauge_spans);
        spans.push(Span::raw(" ".repeat(pad)));
        // Whole pieces or nothing: half a number is worse than none.
        let mut used = 0;
        let mut rest = details.into_iter().peekable();
        while let Some(d) = rest.next_if(|d| used + total(d) <= detail) {
            used += total(&d);
            spans.extend(d);
        }
        if history > 0 {
            spans.push(Span::raw(" ".repeat(detail - used + 2)));
            spans.extend(past);
        }
        let mut lines = vec![Line::from(spans)];
        if two && rest.peek().is_some() {
            let mut spans = vec![Span::raw(" ".repeat(label))];
            for (i, mut d) in rest.enumerate() {
                if i == 0 {
                    // It brings what kept it from the one before.
                    d[0].content = d[0]
                        .content
                        .trim_start_matches([',', ' '])
                        .to_string()
                        .into();
                }
                if total(&spans) + total(&d) > width {
                    break;
                }
                spans.extend(d);
            }
            lines.push(Line::from(spans));
        }
        lines
    };
    let full = |fraction: f64, parts: Vec<(f64, Color)>| {
        let mut spans =
            vec![Span::from(fit(&format!("{:>digits$.0}%", fraction * 100.0), before)).bold()];
        // One bar for the sum, cut into colors: parts rounded one by one would not add up.
        let end: f64 = parts.iter().map(|p| p.0).sum();
        let cells: Vec<char> = bar(end, bar_width).chars().collect();
        let (mut used, mut sum) = (0, 0.0);
        for (part, color) in parts {
            sum += part;
            // The last part that is not zero gets the fractional edge; the others butt together.
            let to = if sum >= end {
                cells.len()
            } else {
                ((sum * bar_width as f64).round() as usize).min(cells.len())
            };
            spans.push(Span::from(String::from_iter(&cells[used..to])).fg(color));
            used = to;
        }
        spans.push(Span::styled("░".repeat(bar_width - used), dim()));
        spans
    };
    let past = |values: &VecDeque<f64>, max: f64, color: fn(f64) -> Color| {
        let shown = values.len().min(history);
        let mut spans = vec![Span::raw(" ".repeat(history - shown))];
        spans.extend(
            values
                .iter()
                .skip(values.len() - shown)
                .map(|v| Span::from(level(v / max).to_string()).fg(color(v / max))),
        );
        spans
    };

    let cores = v.cores.len();
    let mut cpu = vec![vec![Span::raw(format!(
        "{:.1} of {cores} cores",
        v.busy_cores()
    ))]];
    let named = detail >= 60;
    let warmth = |p: Option<&crate::heat::Part>| {
        p.map(|p| {
            let now = p.heat.now;
            let text = Span::from(format!("  {}", degrees(now)));
            vec![match load_color(p.strain(now)) {
                Color::Green => text,
                color => text.fg(color),
            }]
        })
    };
    cpu.extend(warmth(v.heat.cpu()));
    for c in &app.host.clusters {
        let gap = if named {
            format!("   {} ", c.name)
        } else {
            "  ".into()
        };
        let mut strip = vec![Span::styled(gap, dim())];
        for &i in &c.cores {
            let busy = v.cores.get(i).copied().unwrap_or(0.0);
            strip.push(Span::from(level(busy).to_string()).fg(load_color(busy)));
        }
        cpu.push(strip);
    }

    let m = &v.memory;
    let part = |n: u64| n as f64 / m.total.max(1) as f64;
    let mut memory = vec![vec![Span::raw(format!(
        "{} of {}",
        bytes(m.used()),
        bytes(m.total)
    ))]];
    match m.pressure {
        Pressure::Normal => {}
        Pressure::Warning => memory.push(vec![Span::from("  under pressure").yellow().bold()]),
        Pressure::Critical => memory.push(vec![Span::from("  critical pressure").red().bold()]),
    }
    let parts = [(m.app, APPS), (m.wired, WIRED), (m.compressed, COMPRESSED)];
    let parts: Vec<_> = WORDS
        .memory_parts
        .into_iter()
        .zip(parts)
        .filter(|(_, (n, _))| *n > 0)
        .map(|(name, (n, color))| vec![Span::from(format!("  {name} {}", bytes(n))).fg(color)])
        .collect();
    let of_parts: usize = parts.iter().map(|p| total(p)).sum();
    if named || (two && compact && m.pressure == Pressure::Normal && label + of_parts <= width + 2)
    {
        memory.extend(parts);
    } else {
        memory.push(vec![Span::styled(
            format!("  {} available", bytes(m.available())),
            dim(),
        )]);
    }

    let flow = |names: [&'static str; 2], rates: Option<(f64, f64)>| {
        let (names, half) = if compact {
            let half = (width - label) / 2;
            // The name shrinks before the number does.
            let first = |n: &'static str| if half < 15 { &n[..1] } else { n };
            (names.map(first), half.min(17))
        } else {
            (names, gauge / 2)
        };
        let one = |name: &str, n: Option<f64>| {
            let style = match n {
                Some(n) if n >= 1000.0 => Style::new(),
                _ => dim(),
            };
            let n = n.map_or("–".into(), |n| format!("{:>6}/s", decimal(n)));
            Span::styled(fit(&format!("{name} {n}"), half), style)
        };
        let [a, b] = names;
        vec![one(a, rates.map(|r| r.0)), one(b, rates.map(|r| r.1))]
    };
    // A floor on the scale keeps background chatter from looking like a storm.
    let peak = |values: &VecDeque<f64>| values.iter().copied().fold(1e6, f64::max);
    let space = v.space.map_or("– free".into(), |(free, total)| {
        format!("{} free of {}", decimal(free as f64), decimal(total as f64))
    });

    let mut all = vec![
        line(
            "CPU",
            full(v.cpu(), vec![(v.cpu(), load_color(v.cpu()))]),
            cpu,
            past(&v.history.cpu, 1.0, load_color),
        ),
        line(
            "Memory",
            full(
                part(m.used()),
                vec![
                    (part(m.app), APPS),
                    (part(m.wired), WIRED),
                    (part(m.compressed), COMPRESSED),
                ],
            ),
            memory,
            past(&v.history.memory, 1.0, |_| APPS),
        ),
        line(
            "Disk",
            flow(["read", "write"], v.disk),
            vec![vec![Span::raw(space)]],
            past(&v.history.disk, peak(&v.history.disk), |_| FLOW),
        ),
        line(
            "Network",
            flow(["down", "up"], v.net),
            vec![vec![Span::styled(
                format!(
                    "peak {}/s",
                    decimal(v.history.net.iter().copied().fold(0.0, f64::max))
                ),
                dim(),
            )]],
            past(&v.history.net, peak(&v.history.net), |_| FLOW),
        ),
    ];
    // Better no line than a load we cannot read.
    if let Some(gpu) = v.gpu {
        let memory = match gpu.memory_total {
            Some(all) => format!("{} of {} memory", bytes(gpu.memory), bytes(all)),
            None => format!("{} of memory in use", bytes(gpu.memory)),
        };
        let mut gpu_detail = vec![vec![Span::raw(memory)]];
        gpu_detail.extend(warmth(v.heat.gpu()));
        all.insert(
            2,
            line(
                "GPU",
                full(gpu.busy, vec![(gpu.busy, load_color(gpu.busy))]),
                gpu_detail,
                past(&v.history.gpu, 1.0, load_color),
            ),
        );
    }
    if app.pane == Pane::Heat {
        // Work is what makes heat, so the two that do it stay in view.
        all.truncate(if v.gpu.is_some() { 3 } else { 2 });
        all.remove(1);
        if let Some(w) = v.heat.watts {
            let most = v.heat.watts_past.iter().copied().fold(1.0, f64::max);
            all.push(line(
                "Power",
                vec![Span::from(format!("{:>6} ", watts(w))).bold()],
                vec![
                    vec![Span::styled("whole machine", dim())],
                    vec![Span::styled(format!(", peak {}", watts(most)), dim())],
                ],
                past(&v.heat.watts_past, most, |_| FLOW),
            ));
        }
    }
    all.into_iter().flatten().collect()
}

// ── Who is responsible ──

struct Columns {
    name: usize,
    /// 0 if there is none.
    bar: usize,
    gpu: bool,
    memory: bool,
    disk: bool,
    pid: bool,
    user: usize,
    detail: usize,
}

const FIXED: usize = 8 + 1 + 2 + 8 + 2 + 8 + 2 + 6;
const GPU: usize = 2 + 6;

/// `gpu`: whether there is anything to say about it.
fn layout(width: usize, sort: Sort, gpu: bool) -> Columns {
    let bar = (width / 7).clamp(6, 18);
    let user = if width >= 105 { 15 } else { 0 };
    let fixed = FIXED + if gpu { GPU } else { 0 };
    let rest = width.saturating_sub(fixed + bar + user);
    if rest < NAME {
        return narrow_layout(width, sort, gpu);
    }
    let name = rest.min(34);
    let detail = rest - name;
    let all = Columns {
        name,
        bar,
        gpu,
        memory: true,
        disk: true,
        pid: true,
        user,
        detail: 0,
    };
    // A sliver of detail is noise; a longer bar is a more precise one.
    if detail < 22 {
        Columns {
            bar: bar + detail,
            ..all
        }
    } else {
        Columns {
            detail: detail - 2,
            ..all
        }
    }
}

/// A name nobody can read says nothing about who is responsible, so that comes
/// first, then CPU and what the rows are ranked by, then the others.
fn narrow_layout(width: usize, sort: Sort, gpu: bool) -> Columns {
    let ranked = if sort == Sort::Gpu { GPU } else { 10 };
    let mut left = width.saturating_sub(8 + ranked);
    let name = left.min(NAME);
    left -= name;
    let mut take = |want: usize| {
        let fits = left >= want;
        left -= if fits { want } else { 0 };
        fits
    };
    let bar = take(1 + 6);
    let other = take(10);
    let gpu = sort == Sort::Gpu || (gpu && take(GPU));
    let pid = take(8);
    let more = if bar { left.min(8) } else { left };
    Columns {
        name: name + more,
        bar: if bar { 6 + left - more } else { 0 },
        gpu,
        memory: !matches!(sort, Sort::Disk | Sort::Gpu) || other,
        disk: sort == Sort::Disk || (sort != Sort::Gpu && other),
        pid,
        user: 0,
        detail: 0,
    }
}

/// How many cores a full bar stands for, so one bar can show 5% or 1800%.
fn bar_scale(rows: &[Row]) -> f64 {
    let top = rows.iter().filter_map(|r| r.cpu).fold(1.0, f64::max);
    // 1.05: a single thread at "100.3%" should not halve every bar.
    let mut scale = 1.0;
    while scale * 1.05 < top {
        scale *= 2.0;
    }
    scale
}

fn draw_table(f: &mut Buffer, app: &mut App, area: Rect) {
    app.set_page(area.height.saturating_sub(1) as usize);
    let c = layout(area.width as usize, app.sort, app.host.tells_gpu_use);
    let scale = bar_scale(&app.rows);

    let head = |text: String, sort: Option<Sort>| {
        if sort == Some(app.sort) {
            Span::from(text).bold().underlined()
        } else {
            Span::styled(text, dim())
        }
    };
    let what = if app.flat { "Process" } else { "App" };
    let counted = format!("{what}  ({} processes)", app.view.process_count());
    let what = if app.filter.is_empty() {
        if columns(&counted) < c.name {
            counted
        } else {
            what.to_string()
        }
    } else {
        let text = format!("{what} matching “{}”", app.filter);
        if columns(&text) < c.name {
            text
        } else {
            format!("“{}”", app.filter)
        }
    };
    let cores = if scale == 1.0 {
        "= 1 core".into()
    } else {
        format!("= {scale:.0} cores")
    };
    let cores = match c.bar {
        w if columns(&cores) <= w => cores,
        w => Some(format!("0–{:.0}%", scale * 100.0))
            .filter(|t| columns(t) <= w)
            .unwrap_or_default(),
    };
    let mut spans = vec![
        head(fit(&what, c.name), None),
        head(format!("{:>8}", "CPU"), Some(Sort::Cpu)),
    ];
    if c.bar > 0 {
        spans.push(head(format!(" {:>w$}", cores, w = c.bar), None));
    }
    if c.gpu {
        spans.push(head(format!("  {:>6}", "GPU"), Some(Sort::Gpu)));
    }
    if c.memory {
        spans.push(head(format!("  {:>8}", "Memory"), Some(Sort::Memory)));
    }
    if c.disk {
        spans.push(head(format!("  {:>8}", "Disk"), Some(Sort::Disk)));
    }
    if c.pid {
        spans.push(head(format!("  {:>6}", "PID"), None));
    }
    if c.user > 0 {
        spans.push(head(format!("  {}", fit("User", c.user - 2)), None));
    }
    if c.detail > 0 {
        spans.push(head(format!("  {}", fit("Doing", c.detail)), None));
    }
    put(&Line::from(spans), Rect { height: 1, ..area }, f);

    let selected = app.selected_index();
    for (i, row) in app.rows.iter().enumerate().skip(app.scroll).take(app.page) {
        let y = area.y + 1 + (i - app.scroll) as u16;
        let mut line = table_row(row, &c, scale);
        if selected == Some(i) {
            // Reversing colored spans gives a patchwork, so drop their colors.
            for s in &mut line.spans {
                s.style = Style::new().add_modifier(Modifier::REVERSED);
            }
        }
        put(
            &line,
            Rect {
                y,
                height: 1,
                ..area
            },
            f,
        );
    }
    if app.rows.is_empty() && !app.filter.is_empty() {
        let at = Rect {
            y: area.y + 1,
            height: 1,
            ..area
        };
        put(&Line::styled("nothing matches", dim()), at, f);
    }
}

/// Marks the sum of an app that has processes the system says nothing about.
fn at_least(partial: bool, sum: String) -> String {
    if partial {
        format!("≥{sum}")
    } else {
        sum
    }
}

/// An estimate can be too high, so it is not "at least" even if somebody is left out.
fn mark_memory(estimated: bool, partial: bool, sum: String) -> String {
    if estimated {
        format!("~{sum}")
    } else {
        at_least(partial, sum)
    }
}

fn table_row(row: &Row, c: &Columns, scale: f64) -> Line<'static> {
    let idle = row.cpu.unwrap_or(0.0) < IDLE;
    let mut name = match (row.child, row.count) {
        (true, _) => vec![Span::raw(format!("  {}", row.name))],
        (false, 1) => vec![Span::raw(row.name.to_string())],
        (false, 0) => vec![
            Span::raw(row.name.to_string()),
            Span::styled(" exited", dim()),
        ],
        (false, n) => {
            let count = format!(" ×{n}");
            let mixed = if row.mixed { " ≠" } else { "" };
            let open = if row.open { " ▾" } else { "" };
            let marks = columns(&count) + columns(mixed) + columns(open);
            let room = c.name.saturating_sub(marks + 1);
            let shown = if columns(&row.name) > room {
                fit(&row.name, room)
            } else {
                row.name.to_string()
            };
            vec![
                Span::raw(shown),
                Span::styled(count, dim()),
                Span::from(mixed).bold(),
                Span::styled(open, dim()),
            ]
        }
    };
    if total(&name) >= c.name {
        let text: String = name.iter().map(|s| s.content.as_ref()).collect();
        name = vec![Span::raw(fit(&text, c.name.saturating_sub(1)) + " ")];
    } else {
        name.push(Span::raw(" ".repeat(c.name - total(&name))));
    }
    if !idle && !row.child {
        name[0].style = name[0].style.bold();
    }

    let cpu = row.cpu.unwrap_or(0.0);
    let cpu_style = match row.cpu {
        None => dim(),
        Some(_) if idle => dim(),
        Some(c) if c >= 0.9 => Style::new().red().bold(),
        Some(c) if c >= 0.5 => Style::new().yellow().bold(),
        Some(_) => Style::new(),
    };
    let cpu_text = match row.cpu {
        None => "–".into(),
        Some(c) if row.estimated => format!("~{}", percent(c)),
        Some(c) => percent(c),
    };
    let cpu_text = at_least(row.partial.cpu, cpu_text);
    let bar_text = if idle {
        String::new()
    } else {
        bar(cpu / scale, c.bar)
    };
    let quiet = |known: bool, small: bool| if !known || small { dim() } else { Style::new() };
    let gpu = match row.gpu {
        None => "–".into(),
        // Most programs never touch it, and those that do should stand out.
        Some(g) if g < 0.0005 => "0".into(),
        Some(g) => percent(g),
    };
    let gpu = at_least(row.partial.gpu, gpu);
    let memory = row.memory.map_or("–".into(), bytes);
    let memory = mark_memory(row.memory_estimated, row.partial.memory, memory);
    let disk = match row.disk {
        None => "–".into(),
        Some(d) if d < 1000.0 => "0".into(),
        Some(d) => format!("{}/s", decimal(d)),
    };
    let disk = at_least(row.partial.disk, disk);

    // A mark goes in the gap before its column, so that it costs no room.
    let mut spans = name;
    spans.push(Span::styled(format!("{cpu_text:>8}"), cpu_style));
    if c.bar > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::from(fit(&bar_text, c.bar)).fg(load_color(cpu)));
    }
    if c.gpu {
        spans.push(Span::styled(
            format!("{gpu:>8}"),
            quiet(row.gpu.is_some(), row.gpu.unwrap_or(0.0) < IDLE),
        ));
    }
    if c.memory {
        spans.push(Span::styled(
            format!("{memory:>10}"),
            quiet(row.memory.is_some(), row.memory.unwrap_or(0) < 100 << 20),
        ));
    }
    if c.disk {
        spans.push(Span::styled(
            format!("{disk:>10}"),
            quiet(row.disk.is_some(), row.disk.unwrap_or(0.0) < 1000.0),
        ));
    }
    if c.pid {
        let pid = row.pid.map_or(String::new(), |p| p.to_string());
        spans.push(Span::styled(format!("  {pid:>6}"), dim()));
    }
    if c.user > 0 {
        let more = match row.users {
            0 | 1 => String::new(),
            n => format!(" +{}", n - 1),
        };
        let room = c.user - 2 - columns(&more);
        let user = format!("{}{more}", fit(&row.user, room).trim_end());
        let user = fit(&user, c.user - 2);
        spans.push(Span::styled(format!("  {user}"), dim()));
    }
    if c.detail > 0 {
        spans.push(Span::styled(
            format!("  {}", fit(&row.detail.to_string(), c.detail)),
            dim(),
        ));
    }
    Line::from(spans)
}

/// Apps by one resource, largest first, with how much of it they use.
fn ranking(groups: &[Group], by: Sort, room: usize) -> Vec<(&Group, f64)> {
    let amount = |g: &Group| match by {
        Sort::Disk => g.disk.filter(|d| *d >= 1000.0),
        Sort::Cpu => g.cpu.filter(|c| *c >= IDLE),
        Sort::Gpu => g.gpu.filter(|g| *g >= IDLE),
        Sort::Memory => g.memory.map(|m| m as f64),
    };
    let mut all: Vec<_> = groups
        .iter()
        .filter_map(|g| Some((g, amount(g)?)))
        .collect();
    let order = |a: &(&Group, f64), b: &(&Group, f64)| {
        let by_name = || a.0.name.cmp(&b.0.name);
        b.1.total_cmp(&a.1).then_with(by_name)
    };
    if room < all.len() {
        all.select_nth_unstable_by(room, order);
        all.truncate(room);
    }
    all.sort_unstable_by(order);
    all
}

fn amount_text(by: Sort, g: &Group, amount: f64) -> String {
    let (partial, text) = match by {
        Sort::Disk => (g.partial.disk, format!("{}/s", decimal(amount))),
        Sort::Cpu => (g.partial.cpu, percent(amount)),
        Sort::Gpu => (g.partial.gpu, percent(amount)),
        Sort::Memory => {
            let memory = bytes(amount as u64);
            return mark_memory(g.memory_estimated, g.partial.memory, memory);
        }
    };
    at_least(partial, text)
}

fn ranking_title(by: Sort) -> &'static str {
    match by {
        Sort::Disk => "Most disk",
        Sort::Cpu => "Most CPU",
        Sort::Gpu => "Most GPU",
        Sort::Memory => "Most memory",
    }
}

fn draw_ranking(f: &mut Buffer, groups: &[Group], area: Rect, by: Sort) {
    let head = Line::from(ranking_title(by)).bold();
    put(&head, Rect { height: 1, ..area }, f);

    // The last line stays empty to separate the lists, unless it is the only one.
    let room = match area.height {
        2 => 1,
        height => height.saturating_sub(2) as usize,
    };
    let rows = ranking(groups, by, room);
    let largest = rows.first().map_or(1.0, |r| r.1);
    let width = area.width as usize;
    let name_width = (width / 2).min(26);
    let bar_width = width - name_width - 1 - 10;
    let color = if by == Sort::Memory { APPS } else { FLOW };
    // No room for anybody is not the same as nobody.
    if rows.is_empty() && room > 0 {
        let at = Rect {
            y: area.y + 1,
            height: 1,
            ..area
        };
        put(&Line::styled("nobody right now", dim()), at, f);
    }
    for (i, (g, amount)) in rows.into_iter().enumerate() {
        let text = amount_text(by, g, amount);
        let line = Line::from(vec![
            Span::raw(fit(&g.name, name_width)),
            Span::raw(" "),
            Span::from(fit(&bar(amount / largest, bar_width), bar_width)).fg(color),
            Span::raw(format!("{text:>10}")),
        ]);
        put(
            &line,
            Rect {
                y: area.y + 1 + i as u16,
                height: 1,
                ..area
            },
            f,
        );
    }
}

/// The ranking as one line, where there is room for neither a second column nor
/// a list under the table.
fn summary(groups: &[Group], width: usize, by: Sort) -> Line<'static> {
    let mut spans = vec![Span::from(fit(ranking_title(by), 13)).bold()];
    let rows = ranking(groups, by, width / 8);
    if rows.is_empty() {
        spans.push(Span::styled("nobody right now", dim()));
    }
    for (i, (g, amount)) in rows.into_iter().enumerate() {
        let text = amount_text(by, g, amount);
        let name = format!("{}{} ", if i > 0 { "   " } else { "" }, g.name);
        if total(&spans) + columns(&name) + columns(&text) > width {
            break;
        }
        spans.push(Span::raw(name));
        spans.push(Span::styled(text, dim()));
    }
    Line::from(spans)
}

// ── Bottom lines ──

/// Everything about the selection that did not fit in its row.
fn selection(app: &App, width: usize, rows: usize) -> Vec<Line<'static>> {
    let Some(p) = app.selected_proc() else {
        return vec![Line::styled("the selected process has exited", dim())];
    };
    let id = &p.identity;
    if p.estimated {
        let text = "CPU time used by processes that started and finished between two refreshes";
        let lines = wrap_into(text, width, rows);
        return lines.into_iter().map(Line::from).collect();
    }
    let parent = app
        .view
        .procs
        .iter()
        .find(|q| q.key.pid == id.ppid)
        .map_or(String::new(), |q| format!(" ({})", q.identity.name));
    let age = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .saturating_sub(std::time::Duration::from_micros(p.key.start_us));
    let text = format!(
        "{} · pid {} · {} · started {} ago by {}{parent} · {} {}",
        id.name,
        p.key.pid,
        id.user,
        duration(age),
        id.ppid,
        id.path,
        id.detail,
    );
    if rows == 1 {
        return vec![Line::from(fit(&text, width))];
    }
    let lines = wrap_into(&text, width, rows);
    lines.into_iter().map(Line::from).collect()
}

/// Usually one line; two where there is height to spare but no width.
fn footer(app: &App, width: usize, shape: Shape) -> Vec<Line<'static>> {
    let rows = if shape.narrow && shape.tall { 2 } else { 1 };
    let mut lines = if app.typing {
        let hint = "   enter keep · esc clear";
        let mut spans = vec![Span::from("filter: ").bold(), Span::raw(app.filter.clone())];
        // The end is where the typing happens.
        while total(&spans) + 1 > width && !spans[1].content.is_empty() {
            spans[1].content = spans[1].content.chars().skip(1).collect::<String>().into();
        }
        spans.push(Span::from(" ").reversed());
        if !shape.narrow || total(&spans) + columns(hint) <= width {
            spans.push(Span::styled(hint, dim()));
        }
        vec![Line::from(spans)]
    } else if let Some(n) = app.notice(Instant::now()) {
        let lines = if rows > 1 {
            wrap_into(n, width, rows)
        } else {
            vec![fit(n, width)]
        };
        let yellow = |l| Line::from(Span::from(l).yellow());
        lines.into_iter().map(yellow).collect()
    } else {
        keys(app, width, rows, shape.narrow)
    };
    lines.resize(rows, Line::default());
    lines
}

fn keys(app: &App, width: usize, rows: usize, narrow: bool) -> Vec<Line<'static>> {
    let pause = if app.paused { "resume" } else { "pause" };
    let heat = [
        ("q", "quit"),
        ("t", "usage"),
        ("tab", "monitor"),
        ("?", "help"),
        ("↑↓", "select"),
        ("enter", if narrow { "sensors" } else { "every sensor" }),
        (
            "r",
            if narrow {
                "reset"
            } else {
                "reset low and high"
            },
        ),
        ("space", pause),
    ];
    let usage = [
        ("q", "quit"),
        ("t", "temperatures"),
        ("?", "help"),
        ("↑↓", "select"),
        ("enter", "open"),
        ("x", "stop"),
        ("/", "filter"),
        if app.host.tells_gpu_use {
            ("c g m d", "rank by cpu, gpu, memory, disk")
        } else {
            ("c m d", "rank by cpu, memory, disk")
        },
        ("a", if app.flat { "by app" } else { "every process" }),
        ("space", pause),
        ("+ -", "speed"),
    ];
    // Fewer words, and those first that nobody would guess.
    let narrow_usage = [
        ("q", "quit"),
        ("t", "heat"),
        ("?", "help"),
        ("/", "filter"),
        ("x", "stop"),
        ("↑↓", "select"),
        ("enter", "open"),
        if app.host.tells_gpu_use {
            ("c g m d", "rank")
        } else {
            ("c m d", "rank")
        },
        ("a", if app.flat { "by app" } else { "every process" }),
        ("space", pause),
        ("+ -", "speed"),
    ];
    let keys = match app.pane {
        Pane::Usage if narrow => &narrow_usage[..],
        Pane::Usage | Pane::Monitor => &usage[..],
        Pane::Heat => &heat[..],
    };
    let mut lines = vec![Vec::new()];
    for (key, what) in keys {
        let line = lines.last_mut().expect("starts with one");
        let used = total(line) + columns(key) + 1 + columns(what);
        // The space after the last one may be cut off where every column counts.
        if used + if narrow { 0 } else { 3 } > width {
            if lines.len() == rows {
                break;
            }
            lines.push(Vec::new());
        }
        let line = lines.last_mut().expect("starts with one");
        line.push(Span::from(*key).bold());
        let gap = if narrow { "  " } else { "   " };
        line.push(Span::styled(format!(" {what}{gap}"), dim()));
    }
    lines.into_iter().map(Line::from).collect()
}

// ── Dialogs ──

/// Space between the frame of a dialog and its text.
fn margin(area: Rect) -> u16 {
    if area.width < NARROW {
        1
    } else {
        2
    }
}

/// A key and what it does, which can take several lines.
fn entry(area: Rect, key: &'static str, room: usize, what: &str) -> Vec<Line<'static>> {
    let narrow = area.width < NARROW;
    let room = if narrow { room.min(11) } else { room };
    let width = (area.width - 2 - 2 * margin(area)) as usize - room;
    let lines = wrap(what, width).into_iter().enumerate();
    lines
        .map(|(i, text)| {
            let key = if i == 0 { key } else { "" };
            Line::from(vec![Span::from(fit(key, room)).bold(), Span::raw(text)])
        })
        .collect()
}

/// Starts `at` that many lines down. Returns how far down that can be. There is space
/// above and below the text if that makes it no higher than `most`.
fn dialog(
    f: &mut Buffer,
    title: &'static str,
    lines: Vec<Line<'static>>,
    at: usize,
    most: u16,
) -> usize {
    let area = f.area;
    let (side, count) = (margin(area), lines.len() as u16);
    let widest = lines.iter().map(Line::width).max().unwrap_or(0) as u16;
    let width = (widest + 2 + 2 * side).min(area.width);
    let above = u16::from(count + 4 <= most);
    let height = (count + 2 + 2 * above).min(area.height);
    let end = (count + 2 + 2 * above - height) as usize;
    let at = at.min(end);
    let place = Rect {
        x: (area.width - width) / 2,
        y: (area.height - height) / 2,
        width,
        height,
    };
    let mut block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Span::from(format!(" {title} ")).bold())
        .padding(Padding::symmetric(side, above));
    if end > 0 {
        let more = if at < end { " ↓ more " } else { " ↑ more " };
        block = block.title_bottom(Span::from(more).bold());
    }
    Clear.render(place, f);
    Paragraph::new(lines)
        .scroll((at as u16, 0))
        .block(block)
        .render(place, f);
    end
}

/// `below`: lines at the bottom of the screen that have to stay in sight.
fn draw_confirm(f: &mut Buffer, app: &mut App, below: usize) {
    let area = f.area;
    let Some(c) = &mut app.confirm else { return };
    c.painted = true;
    let who = match c.targets.as_slice() {
        [one] => format!("{} (pid {})", c.name, one.pid),
        many => format!("all {} processes of {}", many.len(), c.name),
    };
    let room = (area.width - 2 - 2 * margin(area)) as usize;
    let mut lines = if columns(&who) + 6 <= room {
        vec![Line::from(vec![
            Span::raw("Stop "),
            Span::from(who.clone()).bold(),
            Span::raw("?"),
        ])]
    } else {
        // Never so long that the choices do not fit.
        let lines = wrap_into(&format!("Stop {who}?"), room, 2);
        lines.into_iter().map(|l| Line::from(l).bold()).collect()
    };
    let mut choices = Vec::new();
    if area.height >= 10 {
        choices.push(Line::default());
    }
    choices.extend(entry(area, "y", 11, "ask it to quit"));
    let force = if room < 40 && area.height < 12 {
        "force it" // what that costs is worth a line only if there is one
    } else {
        "force it, losing unsaved work"
    };
    choices.extend(entry(area, "f", 11, force));
    choices.extend(entry(area, "any other", 11, "leave it running"));
    // In the middle of the screen it leaves as much below as above, or one line more.
    let most = area.height - 2 * below as u16 + 1;
    if let Some(mix) = &c.mix {
        let rows = (most as usize).saturating_sub(2 + choices.len());
        // For space above and below, which the dialog has if there is room.
        let rows = if rows >= 8 { rows - 2 } else { rows };
        if lines.len() + 1 > rows {
            lines = vec![Line::from(cut(&format!("Stop {who}?"), room)).bold()];
        }
        if rows > lines.len() {
            lines.extend(mix_lines(mix, room, rows - lines.len()));
        } else {
            let mut kinds = kinds(mix).join(", ");
            let all = format!("Stop {} of ", c.targets.len());
            if columns(&all) + 4 + columns(&kinds) + 3 > room {
                kinds = kinds.replace("with place unknown", "unknown");
            }
            let left = room.saturating_sub(columns(&all) + columns(&kinds) + 3);
            let name = cut(&c.name, left.max(4));
            lines = vec![Line::from(cut(&format!("{all}{name}: {kinds}?"), room)).bold()];
        }
    }
    lines.extend(choices);
    dialog(f, "Stop", lines, 0, most);
}

/// What there is more than one of.
fn kinds(mix: &Mix) -> Vec<String> {
    let mut kinds = Vec::new();
    for (n, what) in [(mix.users, "users"), (mix.places, "places")] {
        if n > 1 {
            kinds.push(format!("{n} {what}"));
        }
    }
    if mix.unknown > 0 {
        kinds.push(format!("{} with place unknown", mix.unknown));
    }
    kinds
}

const DIFFER: &str = "Not all the same: ";

/// What the processes are that would be stopped, in at most `rows` lines.
fn mix_lines(mix: &Mix, room: usize, rows: usize) -> Vec<Line<'static>> {
    let several = mix.users > 1 || mix.places > 1;
    let mut head = kinds(mix);
    // What is not known has a line of its own if it needs one.
    let long = columns(&head.join(", ")) + DIFFER.len() > room;
    let own = long && several && mix.unknown > 0 && rows > 1;
    let unknown = head.pop_if(|_| own);
    let mut head = head.join(", ");
    if several && DIFFER.len() + columns(&head) <= room {
        head.insert_str(0, DIFFER);
    }
    let head = [Some(head), unknown].into_iter().flatten();
    let head = head.map(|l| Line::from(cut(&l, room)).bold());
    let mut lines: Vec<_> = head.collect();
    let all = &mix.origins;
    let shown = match rows - lines.len() {
        left if left >= all.len() => all.len(),
        left => left.saturating_sub(1), // the last line says how many more
    };
    if shown == 0 {
        return lines;
    }
    let counts: Vec<String> = all.iter().map(|o| format!("×{}", o.count)).collect();
    let count_width = counts.iter().map(|c| columns(c)).max().unwrap_or(0);
    let left = room.saturating_sub(count_width + 2);
    let user_width = match (mix.users > 1, mix.by_place()) {
        (false, _) => 0,
        (true, false) => left,
        (true, true) => {
            let names = all[..shown].iter().map(|o| columns(&o.user));
            names.max().unwrap_or(0).min(left / 3)
        }
    };
    let gap = if user_width > 0 { "  " } else { "" };
    let mut lead: Vec<String> = Vec::new();
    for (o, count) in all.iter().zip(&counts).take(shown) {
        lead.push(format!("{count:>count_width$}  {}", fit(&o.user, user_width)) + gap);
    }
    if mix.by_place() {
        // Those that are not shown count too, or they would seem not to be there.
        let known: Vec<&str> = all.iter().filter_map(|o| o.place.as_deref()).collect();
        let left = room - columns(&lead[0]);
        let n = all[..shown].iter().filter(|o| o.place.is_some()).count();
        let mut places = fit_paths(&known, n, left).into_iter();
        for (o, text) in all.iter().zip(&mut lead) {
            let place = o.place.as_ref().and_then(|_| places.next());
            *text += &place.unwrap_or_else(|| cut("place unknown", left));
        }
    }
    lines.extend(lead.iter().map(|l| Line::from(l.trim_end().to_string())));
    if shown < all.len() {
        let what = match (mix.users > 1, mix.by_place()) {
            (true, true) => ", by user and place",
            (true, false) => " users",
            _ => " places",
        };
        let more = format!("and {} more{what}", all.len() - shown);
        lines.push(Line::styled(cut(&more, room), dim()));
    }
    lines
}

fn draw_help(f: &mut Buffer, app: &mut App) {
    let items = if app.pane == Pane::Heat {
        &[
            ("Now", "the sensor closest to its limit, or the hottest one"),
            ("Low, High", "since wut started, or since you pressed r"),
            (
                "Limit",
                "where the part slows down or shuts off, if it says",
            ),
            (
                "Colors",
                "how close that is; without a limit, what is usual",
            ),
            ("Power", "what the part draws"),
            ("–", "unknown: the system will not say"),
            ("", ""),
            ("↑ ↓  j k", "select"),
            ("enter  ← →", "show or hide every sensor of a part"),
            ("r", "start low and high again from now"),
            ("t", "back to who is using what"),
            ("tab", "on to the monitor"),
            ("space", "freeze the screen"),
        ][..]
    } else {
        &[
            ("100% CPU", "one core kept busy; a program can use several"),
            ("100% GPU", "all the time of a whole graphics processor"),
            ("Averages", "CPU, GPU and disk are over the last second"),
            ("Memory", WORDS.process_memory),
            ("~", WORDS.estimated),
            ("≥", "at least: part of the app is unknown"),
            ("–", "unknown: the system will not say without sudo"),
            ("≠", "programs of one name in different places"),
            ("", ""),
            ("↑ ↓  j k", "select, and hold rows still"),
            ("enter  ← →", "open or close an app's processes"),
            ("x", "stop the selection (asks; answer after half a second)"),
            ("/", "filter by name, arguments, user or pid"),
            ("c  g  m  d", "rank by CPU, GPU, memory or disk"),
            ("a", "one row per app, or per process"),
            ("t", "temperatures, fans and power"),
            ("tab", "the same, and then the monitor"),
            ("space", "freeze the screen"),
            ("+  -", "refresh faster or slower"),
            ("esc", "drop the selection, then the filter"),
        ][..]
    };
    let area = f.area;
    let mut lines: Vec<Line> = items
        .iter()
        .flat_map(|(key, what)| match *key {
            "" => vec![Line::default()],
            key => entry(area, key, 13, what),
        })
        .collect();
    if app.pane == Pane::Usage && !app.host.is_root {
        lines.push(Line::default());
        let room = (area.width - 2 - 2 * margin(area)) as usize;
        let hint = wrap(WORDS.root_hint, room).into_iter();
        lines.extend(hint.map(|l| Line::styled(l, dim())));
    }
    let end = dialog(f, "Help", lines, app.help_at, area.height);
    app.set_help_end(end);
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::app::tests::{host, proc};
    use crate::model::{PerFigure, Remark, View};
    use crate::sys::{Gpu, Memory};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use unicode_width::UnicodeWidthStr;

    pub fn demo() -> App {
        let mut a = App::new(host(), 250);
        let mut procs: Vec<_> = (0..60)
            .map(|i| {
                proc(
                    100 + i,
                    &format!("app{}", i % 40),
                    0.9 / f64::from(i + 1),
                    50 * i as u64,
                )
            })
            .collect();
        procs.push(proc(
            9,
            "日本語のとても長い名前のアプリケーション",
            7.5,
            4000,
        ));
        for (p, gpu) in procs.iter_mut().zip([0.31, 0.004]) {
            p.gpu = Some(gpu);
        }
        procs[3].cpu = None;
        procs[3].memory = None;
        (procs[3].withheld.cpu, procs[3].withheld.memory) = (true, true);
        a.update(
            View {
                cores: (0..18).map(|i| f64::from(i) / 18.0).collect(),
                memory: Memory {
                    total: 64 << 30,
                    app: 40 << 30,
                    wired: 4 << 30,
                    compressed: 2 << 30,
                    ..Memory::default()
                },
                gpu: Some(Gpu {
                    busy: 0.4,
                    memory: 1 << 30,
                    memory_total: None,
                }),
                disk: Some((12e6, 340.0)),
                net: Some((0.0, 999e6)),
                space: Some((312 << 30, 994 << 30)),
                verdict: vec![Remark {
                    tone: Tone::Notice,
                    text: "CPU busy, led by app0".into(),
                }],
                ..View::of(procs)
            },
            Instant::now(),
        );
        a
    }

    pub fn screen(a: &mut App, w: u16, h: u16) -> Vec<String> {
        let mut b = Buffer::empty(Rect::new(0, 0, w, h));
        draw(&mut b, a);
        (0..h)
            .map(|y| (0..w).map(|x| b[(x, y)].symbol().to_string()).collect())
            .collect()
    }

    #[test]
    fn draws_at_every_size_in_every_state() {
        for w in [
            0, 1, 20, 30, 33, 36, 42, 50, 60, 65, 79, 80, 100, 119, 120, 150, 300,
        ] {
            for h in [0, 1, 5, 6, 8, 10, 12, 18, 24, 30, 36, 56, 100] {
                let mut a = demo();
                screen(&mut a, w, h);
                press(&mut a, KeyCode::Down);
                screen(&mut a, w, h);
                press(&mut a, KeyCode::Char('x'));
                screen(&mut a, w, h);
                a.confirm = None;
                a.help = true;
                screen(&mut a, w, h);
            }
        }
    }

    #[test]
    fn the_essentials_survive_80_by_24() {
        let mut a = demo();
        let s = screen(&mut a, 80, 24).join("\n");
        for want in [
            "CPU busy, led by app0",
            "of 18 cores",
            "46.0 GB of 64.0 GB",
            "750.0%",
            "Most memory",
            "q quit",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
    }

    fn press(a: &mut App, code: KeyCode) {
        a.key(KeyEvent::new(code, KeyModifiers::NONE), Instant::now());
    }

    /// A phone held upright, without and with its keyboard, and a small pane.
    #[test]
    fn the_essentials_survive_a_phone() {
        let has = |w, h, wanted: &[&str]| {
            let s = screen(&mut demo(), w, h).join("\n");
            for want in wanted {
                assert!(s.contains(want), "no {want:?} at {w}×{h} in\n{s}");
            }
        };
        let always = [
            "CPU busy, led by app0",
            "of 18 cores",
            "46.0 GB of 64.0 GB",
            "750.0%",
            "app0 ×2",
            "x stop",
        ];
        let tall = [
            "18.0 GB available",
            "1.0 GB of memory in use",
            "335 GB free of 1.1 TB",
            "peak",
            "Most memory",
            "Most disk",
            "c g m d rank",
        ];
        for (w, h) in [(42, 45), (42, 20), (42, 12), (50, 45), (60, 20), (79, 15)] {
            has(w, h, &always);
        }
        has(42, 45, &tall);
        has(42, 20, &["GPU", "Disk", "Network", "Most memory"]);
        has(42, 12, &["GPU  40%", "Disk  12 MB/s", "Net 999 MB/s"]);
        has(30, 6, &["CPU busy", "CPU", "Memory", "750.0%"]);
    }

    #[test]
    fn names_can_be_read_and_headings_stand_over_their_columns() {
        let sorts = [Sort::Cpu, Sort::Gpu, Sort::Memory, Sort::Disk];
        for (w, tells_gpu_use) in (40..200).flat_map(|w| [(w, true), (w, false)]) {
            for sort in sorts
                .into_iter()
                .filter(|s| tells_gpu_use || *s != Sort::Gpu)
            {
                let c = layout(w, sort, tells_gpu_use);
                assert!(c.name >= NAME, "{} of {w}", c.name);
                assert!(match sort {
                    Sort::Disk => c.disk,
                    Sort::Gpu => c.gpu,
                    Sort::Cpu | Sort::Memory => c.memory,
                });
                assert!(!c.gpu || tells_gpu_use);
                let mut a = demo();
                a.host.tells_gpu_use = tells_gpu_use;
                for p in &mut a.view.procs {
                    p.gpu = Some(0.25);
                }
                a.view = View::of(a.view.procs);
                press(&mut a, KeyCode::Char('a'));
                press(&mut a, KeyCode::Char('a'));
                a.sort = sort;
                let area = Rect::new(0, 0, w as u16, 12);
                let mut b = Buffer::empty(area);
                draw_table(&mut b, &mut a, area);
                let line = |y| -> Vec<char> {
                    let cells = (0..w as u16).map(|x| b[(x, y)].symbol());
                    cells.flat_map(|s| s.chars().next()).collect()
                };
                let (head, row) = (line(0), line(1));
                // Right-aligned: a heading ends where its values end.
                let ends = |name: &str| {
                    let text: String = head.iter().collect();
                    let at = text.find(name)?;
                    Some(text[..at].chars().count() + name.len() - 1)
                };
                assert_eq!(row[ends("CPU").unwrap()], '%', "at {w}");
                if let Some(end) = ends("Memory") {
                    assert_eq!(row[end], 'B', "at {w}");
                }
                if let Some(end) = ends("GPU") {
                    assert_eq!(row[end], '%', "at {w}");
                }
                assert_eq!(ends("GPU").is_some(), c.gpu);
                assert_eq!(ends("Memory").is_some(), c.memory);
                assert_eq!(ends("Disk").is_some(), c.disk);
            }
        }
    }

    /// The largest there are, each with a mark in front.
    #[test]
    fn a_mark_moves_no_column_and_touches_no_other() {
        let mut v = partly_hidden();
        let p = &mut v.procs[0];
        (p.cpu, p.gpu) = (Some(12.345), Some(1.0));
        (p.memory, p.disk) = (Some(99 << 30), Some(999e6));
        let marked = View::of(v.procs.clone());
        v.procs[1].withheld = PerFigure::default();
        let plain = View::of(v.procs);
        let sorts = [Sort::Cpu, Sort::Gpu, Sort::Memory, Sort::Disk];
        for (w, sort) in (40..200).flat_map(|w| sorts.map(|s| (w, s))) {
            let row = |v: &View| {
                let mut a = App::new(host(), 250);
                a.sort = sort;
                a.update(v.clone(), Instant::now());
                let area = Rect::new(0, 0, w, 12);
                let mut b = Buffer::empty(area);
                draw_table(&mut b, &mut a, area);
                let line = (1..12).map(|y| -> String {
                    (0..w).map(|x| b[(x, y)].symbol().to_string()).collect()
                });
                line.into_iter().find(|l| l.contains("mixed")).unwrap()
            };
            let (marked, plain) = (row(&marked), row(&plain));
            assert!(marked.matches('≥').count() >= 2, "{w}: {marked}");
            assert!(!plain.contains('≥'));
            assert_eq!(marked.replace('≥', " "), plain);
            assert_eq!(marked.matches(" ≥").count(), marked.matches('≥').count());
        }
    }

    #[test]
    fn a_long_answer_takes_two_lines_and_moves_nothing() {
        let mut a = demo();
        let cpu = |s: &[String]| s.iter().position(|l| l.contains("of 18 cores"));
        let short = cpu(&screen(&mut a, 42, 40));
        let remark = |text: &str| Remark {
            tone: Tone::Notice,
            text: text.into(),
        };
        a.view.verdict = vec![
            remark("CPU has room, mostly rustc"),
            remark("memory tight, Safari holds 9 GB"),
        ];
        let s = screen(&mut a, 42, 40);
        assert!(s[0].contains("CPU has room, mostly rustc"), "{s:#?}");
        assert!(s[1].contains("memory tight, Safari holds 9 GB"), "{s:#?}");
        assert_eq!(cpu(&s), short);
        a.view.verdict.push(remark("and a great deal more"));
        for w in 30..80 {
            for rows in [1, 2] {
                for line in title_lines(&a, w, rows) {
                    assert!(line.width() <= w, "{line:?}");
                }
                let all = title_lines(&a, w, rows);
                let last = all.last().unwrap().to_string();
                assert!(all.len() <= rows);
                if w < 50 {
                    assert!(last.trim_end().ends_with('…'), "{w}: {last}");
                }
            }
        }
    }

    #[test]
    fn a_screen_that_stands_still_says_so_at_every_size() {
        for w in 30..200 {
            for h in [6, 12, 24, 45] {
                let mut a = demo();
                a.paused = true;
                assert!(screen(&mut a, w, h)[0].contains("PAUSED"), "{w}×{h}");
            }
        }
    }

    #[test]
    fn all_of_the_help_can_be_reached() {
        for (w, h) in [(30, 8), (42, 20), (42, 45), (80, 12), (80, 24)] {
            let mut a = demo();
            press(&mut a, KeyCode::Char('?'));
            let mut seen = screen(&mut a, w, h).concat();
            for _ in 0..90 {
                if !seen.contains("↓ more") {
                    break;
                }
                press(&mut a, KeyCode::Down);
                assert!(a.help);
                seen = seen.replace("↓ more", "") + &screen(&mut a, w, h).concat();
            }
            for want in ["100% CPU", "≠ ", "esc ", "sudo."] {
                assert!(seen.contains(want), "no {want:?} at {w}×{h}");
            }
            press(&mut a, KeyCode::Enter);
            assert!(!a.help);
        }
    }

    #[test]
    fn the_choices_of_a_question_are_always_there() {
        for w in [30, 42, 80, 120] {
            for h in [7, 8, 12, 24, 45] {
                let mut a = demo();
                press(&mut a, KeyCode::Down);
                press(&mut a, KeyCode::Char('x'));
                let s = screen(&mut a, w, h).join("\n");
                for want in ["Stop ", "ask it to quit", "force it", "any other"] {
                    assert!(s.contains(want), "no {want:?} at {w}×{h} in\n{s}");
                }
            }
        }
    }

    const PHONES_TOO: [(u16, u16); 3] = [(80, 24), (42, 45), (42, 20)];

    /// `who` is what `app` is made of: user and place.
    fn made_of(who: &[(&str, &str)]) -> App {
        let mut a = App::new(host(), 250);
        let mut procs: Vec<_> = (100..)
            .zip(who)
            .map(|(pid, (user, place))| crate::origin::tests::at(pid, user, place))
            .collect();
        procs.push(proc(9, "plain", 0.0, 0));
        a.update(View::of(procs), Instant::now());
        press(&mut a, KeyCode::Down);
        a
    }

    /// What is on the screen when that is to be stopped.
    fn question(who: &[(&str, &str)], w: u16, h: u16) -> String {
        let mut a = made_of(who);
        press(&mut a, KeyCode::Char('x'));
        screen(&mut a, w, h).join("\n")
    }

    #[track_caller]
    fn has(s: &str, wanted: &[&str]) {
        for want in wanted {
            assert!(s.contains(want), "no {want:?} in\n{s}");
        }
    }

    #[test]
    fn a_row_of_programs_in_different_places_is_marked() {
        let line = |a: &mut App, w, h| {
            let s = screen(a, w, h);
            s.into_iter().find(|l| l.contains("app ×")).unwrap()
        };
        for (w, h) in PHONES_TOO {
            let mut a = made_of(&[("me", "/a/app"), ("me", "/b/app")]);
            assert!(line(&mut a, w, h).contains("app ×2 ≠ "), "{w}×{h}");
            press(&mut a, KeyCode::Enter);
            assert!(line(&mut a, w, h).contains("app ×2 ≠ ▾ "), "{w}×{h}");
            // Neither another user nor an unknown place is a different place.
            for other in [("root", "/a/app"), ("me", "")] {
                let mut a = made_of(&[("me", "/a/app"), other]);
                assert!(!line(&mut a, w, h).contains('≠'), "{w}×{h}");
            }
        }
        // A name that has to be cut leaves the mark alone.
        let mut a = made_of(&[("me", "/a/app"), ("me", "/b/app")]);
        for p in &mut a.view.procs {
            let id = std::sync::Arc::get_mut(&mut p.identity).unwrap();
            id.group = "a very long name that fits in no column at all".into();
        }
        a.update(View::of(a.view.procs.clone()), Instant::now());
        for w in 40..200 {
            has(&screen(&mut a, w, 24).join("\n"), &["… ×3 ≠ "]);
        }
    }

    #[test]
    fn a_row_says_how_many_users_it_has() {
        let users = [("_windowserver", "/a"), ("me", "/a"), ("root", "/a")];
        let s = screen(&mut made_of(&users), 110, 24).join("\n");
        has(&s, &["… +2 "]);
        let s = screen(&mut made_of(&users[1..2]), 110, 24).join("\n");
        assert!(!s.contains('+'), "{s}");
    }

    #[test]
    fn the_question_lists_what_is_not_the_same() {
        let (a, b) = ("/Applications/app.app", "/x/Downloads/app.app");
        for (w, h) in PHONES_TOO {
            let ask = |who: &[(&str, &str)], wanted: &[&str]| {
                let s = question(who, w, h);
                has(&s, &["Stop all", "ask it to quit", "force it", "any other"]);
                has(&s, wanted);
                s
            };
            ask(
                &[("me", a), ("me", b), ("me", b)],
                &[
                    "Not all the same: 2 places ",
                    "×2  /x/Downloads/app.app",
                    "×1  /Applications/app.app",
                ],
            );
            let s = ask(
                &[("me", a), ("root", a), ("root", a)],
                &["Not all the same: 2 users ", "×2  root", "×1  me"],
            );
            assert!(!s.contains(a), "the same for all\n{s}");
            ask(
                &[("me", a), ("root", b)],
                &[
                    "Not all the same: 2 users, 2 places ",
                    "×1  me    /Applications/app.app",
                    "×1  root  /x/Downloads/app.app",
                ],
            );
            let s = ask(
                &[("me", a), ("me", a), ("me", "")],
                &["1 with place unknown", "×2  /App", "×1  place unknown"],
            );
            assert!(!s.contains("Not all"), "nobody knows\n{s}");
            let s = ask(&[("me", a), ("me", b), ("root", "")], &["×1  root  place"]);
            has(&s, &["2 users, 2 places", "1 with place unknown"]);
            assert!(!question(&[("me", a), ("me", a)], w, h).contains("Not all"));
        }
    }

    #[test]
    fn the_question_says_which_key_does_what() {
        for (w, h) in PHONES_TOO {
            let s = question(&[("me", "/a")], w, h);
            for (key, what) in [("y", "ask it to quit"), ("f", "force it")] {
                let before = s.lines().find_map(|l| Some(l.split_once(what)?.0));
                let last = before.and_then(|b| b.split_whitespace().last());
                assert_eq!(last, Some(key), "{what} at {w}×{h} in\n{s}");
            }
        }
    }

    /// However many there are, and however long their names.
    #[test]
    fn a_long_list_leaves_room_for_the_choices() {
        let long = |i| format!("/Volumes/{}/{i:02}/app.app", "deep/".repeat(30));
        let places: Vec<String> = (0..60).map(long).collect();
        let who: Vec<_> = places.iter().map(|p| ("some.long.name", &**p)).collect();
        let mut two = who.clone();
        two[0].0 = "me";
        for (who, what) in [(who, " places "), (two, ", by user and place ")] {
            for (w, h) in PHONES_TOO {
                let s = question(&who, w, h);
                let listed = s.matches("/app.app").count();
                assert!(listed >= 2, "{s}");
                let more = format!("and {} more{what}", 60 - listed);
                has(&s, &["Stop all 60", "60 places", "/00/app.app", &more]);
                has(&s, &["ask it to quit", "force it", "any other"]);
            }
        }
        let users: Vec<_> = (0..60).map(|i| format!("user{i}")).collect();
        let who: Vec<_> = users.iter().map(|u| (&**u, "/a")).collect();
        has(&question(&who, 42, 20), &["and 5", " more users "]);
    }

    /// The question must not hide what is said about an answer, wherever one that has
    /// nothing to list does not. It is no wider for a list that fits.
    #[test]
    fn what_differs_is_said_at_every_size_beside_what_an_answer_got() {
        let early = |who: &[(&str, &str)], w, h| {
            let mut a = made_of(who);
            press(&mut a, KeyCode::Char('x'));
            press(&mut a, KeyCode::Char('y'));
            screen(&mut a, w, h)
        };
        // Here there is one line for all of it.
        has(
            &question(&[("me", "/a"), ("me", "")], 30, 8),
            &["of app: 1 unknown?"],
        );
        let places: Vec<String> = (0..30).map(|i| format!("/{i}/app")).collect();
        let many: Vec<_> = places.iter().map(|p| ("me", &**p)).collect();
        for w in [30, 33, 36, 42, 60, 79, 80, 120, 160] {
            for h in 7..50 {
                let plain = early(&[("me", "/a"), ("me", "/a")], w, h);
                for (who, what) in [(&many[..2], "2 places"), (&many, "30 places")] {
                    let s = early(who, w, h);
                    let all = s.join("\n");
                    has(&all, &["Stop ", what, "ask it to quit", "any other"]);
                    let last = h as usize - 1;
                    if plain[last].contains("not stopped") || w >= 42 {
                        assert_eq!(s[last], plain[last], "{w}×{h}\n{all}");
                    }
                    if w >= 80 {
                        let frame = s.iter().find(|l| l.contains("╭ Stop")).unwrap();
                        let width = frame.matches('─').count();
                        assert!(width < 60, "{width} of {w}\n{all}");
                    }
                }
            }
        }
    }

    #[test]
    fn places_can_be_told_apart_however_little_room_there_is() {
        let name = "A program with a name of some length.app";
        let folders = |f: &dyn Fn(usize) -> String| -> Vec<String> { (0..12).map(f).collect() };
        for all in [
            folders(&|i| format!("/Users/me/Library/Some/Where/copy {i}/{name}")),
            folders(&|i| format!("/{i}/Library/Some/Where/Deep/Down/In/The/Disk/{name}")),
            folders(&|i| format!("/Users/me/a-long-name-for-a-folder-of-release-{i:02}/{name}")),
            // Two at a time have the same start, or the same end.
            folders(&|i| format!("/srv/{}/quite/some/way/down/{}/{name}", i / 2, i % 2)),
            folders(&|i| match i {
                0 => format!("/{name}"),
                i => format!("/Volumes/Backup of the disk/{i}/below/that/too/{name}"),
            }),
            // The difference is in the middle of a name that is too long.
            folders(&|i| {
                let long = "a-rather-long-folder-name-for-build";
                format!("/opt/{long}-{i:02}-of-the-nightly-series/Some Long Program Name.app")
            }),
            folders(&|i| {
                let python = format!("cpython-3.12.{i}-macos-aarch64-none");
                format!("/Users/me/.local/share/uv/python/{python}/bin/python3.12")
            }),
            // One goes on where another ends.
            folders(&|i| {
                format!("/A{}", format!("/{name}").repeat(i % 2 + 1)) + &"/B".repeat(i / 2)
            }),
            // With as much as there is room for, the second reads like what tells the third.
            vec![
                "/some-folder-with-quite-a-name/X-1.2.3-arm/copy 2/x.app".into(),
                "/copy/long-name-of-b-folder/X-1.2.4-arm/X-1.2.4-arm".into(),
                "/copy/long-name-of-b-folder/X-1.2.4-arm/X-1.2.4-arm/X-1.2.4-arm".into(),
            ],
        ] {
            let paths: Vec<&str> = all.iter().map(|p| &**p).collect();
            let twice = paths.repeat(2);
            for room in 24..100 {
                // The same place, for two users.
                let mut cut = fit_paths(&twice, twice.len(), room);
                assert_eq!(cut.split_off(all.len()), cut);
                assert!(cut.iter().all(|c| columns(c) <= room), "{room} {cut:#?}");
                let told: std::collections::HashSet<_> = cut.iter().collect();
                assert_eq!(told.len(), all.len(), "{room} {cut:#?}");
                assert!(!cut.iter().any(|c| c == "…"), "{room} {cut:#?}");
            }
            assert_eq!(fit_paths(&paths, all.len(), 300), paths);
        }
    }

    #[test]
    fn an_answer_that_came_too_soon_is_said_beside_the_question() {
        for (w, h) in [(80, 24), (42, 45), (42, 20)] {
            for key in ['y', 'f'] {
                let mut a = demo();
                press(&mut a, KeyCode::Down);
                press(&mut a, KeyCode::Char('x'));
                press(&mut a, KeyCode::Char(key));
                let s = screen(&mut a, w, h).join("\n");
                let said = format!("not stopped: {key} came too soon to count");
                for want in [&said, "ask it to quit", "any other"] {
                    assert!(s.contains(want), "no {want:?} at {w}×{h} in\n{s}");
                }
            }
        }
    }

    #[test]
    fn a_list_without_room_does_not_say_nobody() {
        for h in 6..40 {
            let mut a = demo();
            a.view.groups[0].disk = Some(5e6);
            for w in [42, 80, 130] {
                let s = screen(&mut a, w, h).join("\n");
                assert!(!s.contains("nobody"), "{w}×{h}\n{s}");
            }
        }
    }

    /// The layouts for little room are for little room.
    #[test]
    fn an_ordinary_terminal_is_neither_narrow_nor_tall() {
        for (w, h) in [(80, 24), (80, 40), (100, 50), (120, 80), (200, 50)] {
            let shape = Shape::of(Rect::new(0, 0, w, h));
            assert!(!shape.narrow && !shape.tall, "{w}×{h}");
        }
        let phone = Shape::of(Rect::new(0, 0, 42, 45));
        assert!(phone.narrow && phone.tall);
    }

    /// Half a core strip would look like a machine with fewer cores.
    #[test]
    fn core_groups_are_shown_whole_or_not_at_all() {
        for w in 40..200 {
            let line = &screen(&mut demo(), w, 24)[2];
            let after = line.split("cores").nth(1).unwrap_or("");
            // History, when there is any, comes after a wide gap.
            let strip = after.split("     ").next().unwrap_or("");
            let shown = strip.chars().filter(|c| ('▁'..='█').contains(c)).count();
            assert!(
                [0, 6, 18].contains(&shown),
                "{shown} cores at width {w}: {line}"
            );
        }
    }

    /// `parts` are gigabytes of 16: apps, wired, packed.
    fn with_memory(parts: [u64; 3]) -> App {
        let mut a = demo();
        let [app, wired, compressed] = parts.map(|gb| gb << 30);
        a.view.memory = Memory {
            total: 16 << 30,
            app,
            wired,
            compressed,
            ..Memory::default()
        };
        a
    }

    /// The number beside a memory bar in percent, the cells it fills, and its width.
    fn memory_bar(parts: [u64; 3], w: u16, h: u16) -> (f64, f64, usize) {
        let s = screen(&mut with_memory(parts), w, h);
        let mut lines = s
            .iter()
            .filter_map(|l| l.trim_start().strip_prefix("Memory"));
        let (number, rest) = lines.next().unwrap().split_once('%').unwrap();
        let bar = rest.trim_start().chars();
        let cells: Vec<_> = bar.take_while(|c| ('█'..='░').contains(c)).collect();
        // From a full block to one eighth, the characters are in order.
        let eighths = |c: &char| match c {
            '█'..='▏' => '▏' as u32 - *c as u32 + 1,
            _ => 0,
        };
        let filled = f64::from(cells.iter().map(eighths).sum::<u32>()) / 8.0;
        (number.trim().parse().unwrap(), filled, cells.len())
    }

    #[test]
    fn the_memory_bar_is_as_long_as_its_number_says() {
        for (w, h) in [(80, 24), (120, 40), (42, 45), (42, 20)] {
            for parts in [
                [10, 1, 4],
                [2, 2, 10],
                [4, 4, 4],
                [1, 1, 14],
                [0, 0, 8],
                // Nothing is packed on Linux.
                [8, 0, 0],
                [10, 2, 0],
                [11, 2, 0],
                [12, 3, 0],
                [13, 2, 0],
            ] {
                let (number, filled, width) = memory_bar(parts, w, h);
                let shown = filled / width as f64 * 100.0;
                // The number is rounded to one percent, the bar to an eighth of a cell.
                let rounding = 0.5 + 100.0 / 16.0 / width as f64;
                assert!(
                    (shown - number).abs() <= rounding + 1e-9,
                    "{parts:?} at {w}×{h}: {number}%, but {filled} of {width} cells = {shown:.1}%"
                );
            }
        }
    }

    #[test]
    fn a_part_of_memory_that_is_zero_has_no_color() {
        for (w, h) in [(80, 24), (120, 40), (42, 45), (42, 20)] {
            for (parts, packed) in [([10, 1, 4], true), ([9, 1, 0], false), ([7, 2, 0], false)] {
                let mut b = Buffer::empty(Rect::new(0, 0, w, h));
                draw(&mut b, &mut with_memory(parts));
                let drawn = b.content.iter().any(|c| c.fg == COMPRESSED);
                assert_eq!(drawn, packed, "{parts:?} at {w}×{h}");
            }
        }
    }

    /// The first parts can take every cell, and nothing promises that the parts add
    /// up to no more than there is.
    #[test]
    fn a_full_memory_bar_stays_within_its_width() {
        for (w, h, width) in [(80, 24, 22), (120, 40, 30)] {
            for parts in [[16, 0, 0], [15, 1, 0], [12, 4, 1], [16, 16, 16]] {
                let (_, filled, cells) = memory_bar(parts, w, h);
                assert_eq!(
                    (filled, cells),
                    (width as f64, width),
                    "{parts:?} at {w}×{h}"
                );
            }
        }
    }

    #[test]
    fn unknown_is_a_dash_and_never_zero() {
        let mut p = proc(1, "secret", 0.0, 0);
        (p.cpu, p.gpu, p.memory, p.disk) = (None, None, None, None);
        let mut a = App::new(host(), 250);
        a.update(View::of(vec![p]), Instant::now());
        let s = screen(&mut a, 100, 24);
        let row = s.iter().find(|l| l.contains("secret")).unwrap();
        assert_eq!(row.matches('–').count(), 4, "{row}");
        // Read, written and free; received and sent.
        for (label, dashes) in [("Disk ", 3), ("Network", 2)] {
            let row = s.iter().find(|l| l.contains(label)).unwrap();
            assert_eq!(row.matches('–').count(), dashes, "{row}");
        }
    }

    /// An app of which the system shows us one process of two, and one that it shows all of.
    fn partly_hidden() -> View {
        let mut procs = vec![
            proc(1, "mixed", 0.5, 200),
            proc(2, "mixed", 0.0, 0),
            proc(3, "seen", 0.4, 100),
            proc(4, "seen", 0.1, 100),
        ];
        (procs[0].gpu, procs[0].disk) = (Some(0.2), Some(5e6));
        let p = &mut procs[1];
        (p.cpu, p.gpu, p.memory, p.disk) = (None, None, None, None);
        p.withheld = PerFigure {
            cpu: true,
            gpu: true,
            memory: true,
            disk: true,
        };
        View::of(procs)
    }

    /// As when some of its processes are ours to see and others are not.
    #[test]
    fn a_sum_that_leaves_somebody_out_is_marked_as_a_lower_bound() {
        let mut a = App::new(host(), 250);
        a.update(partly_hidden(), Instant::now());
        let s = screen(&mut a, 100, 24);
        let row = s.iter().find(|l| l.contains("mixed ×2")).unwrap();
        for want in [" ≥50.0% ", " ≥20.0% ", " ≥200 MB ", " ≥5.0 MB/s "] {
            assert!(row.contains(want), "no {want:?} in {row}");
        }
        let row = s.iter().find(|l| l.contains("seen")).unwrap();
        assert!(!row.contains('≥'), "{row}");
        // The rankings say so too, as a line and as a list.
        for (w, h) in [(100, 24), (42, 45), (130, 30)] {
            let s = screen(&mut a, w, h).join("\n");
            let below = &s[s.find("Most memory").unwrap()..];
            for want in ["≥200 MB", "≥5.0 MB/s"] {
                assert!(below.contains(want), "no {want:?} at {w}×{h} in\n{s}");
            }
        }
    }

    /// As with forked processes on Linux that are not ours.
    #[test]
    fn memory_that_may_be_counted_twice_is_marked_as_an_estimate() {
        let mut procs = vec![
            proc(1, "forky", 0.5, 400),
            proc(2, "forky", 0.0, 400),
            proc(3, "seen", 0.4, 100),
            proc(4, "both", 0.3, 300),
            proc(5, "both", 0.0, 0),
        ];
        for i in [0, 1, 3] {
            procs[i].memory_estimated = true;
        }
        procs[4].memory = None;
        procs[4].withheld.memory = true;
        let mut a = App::new(host(), 250);
        a.sort = Sort::Memory;
        a.update(View::of(procs), Instant::now());
        for (w, h) in [(80, 24), (42, 45), (42, 20)] {
            let s = screen(&mut a, w, h);
            let row = |name| s.iter().find(|l| l.contains(name)).unwrap();
            assert!(row("forky ×2").contains(" ~800 MB"), "{w}×{h}\n{s:#?}");
            // It can be too high, so it is not "at least" either.
            assert!(row("both ×2").contains(" ~300 MB"), "{w}×{h}\n{s:#?}");
            assert!(row("seen").contains("  100 MB"), "{w}×{h}\n{s:#?}");
            let s = s.join("\n");
            let below = &s[s.find("Most memory").unwrap()..];
            assert!(below.contains("~800 MB"), "{w}×{h}\n{s}");
            assert!(!s.contains('≥'), "{w}×{h}\n{s}");
        }
        press(&mut a, KeyCode::Char('a'));
        let s = screen(&mut a, 80, 24).join("\n");
        assert_eq!(s.matches(" ~400 MB").count(), 2, "{s}");
    }

    #[test]
    fn the_pace_is_a_short_number() {
        let all = [50, 100, 250, 300, 1500, 10_000].map(pace);
        assert_eq!(
            all,
            ["20×/s", "10×/s", "4×/s", "3.3×/s", "0.7×/s", "0.1×/s"]
        );
    }

    /// Anybody can name their files. What is in a cell is what the terminal gets.
    #[test]
    fn no_name_can_talk_to_the_terminal() {
        let evil = "/tmp/\x1b]0;owned\x07/\u{9b}2J/evil";
        let args = [evil.to_string(), evil.to_string()];
        let (group, name, detail) = crate::identity::describe(&crate::identity::Raw {
            comm: "\x1b[2J",
            path: evil,
            args: &args,
            responsible: None,
            program: None,
            home: "",
        });
        let mut p = proc(5, "x", 0.5, 1);
        p.identity = std::sync::Arc::new(crate::identity::Identity {
            group: group.into(),
            name: name.into(),
            detail: detail.into(),
            path: crate::identity::clean(evil),
            ..Default::default()
        });
        let mut a = App::new(host(), 250);
        a.update(View::of(vec![p]), Instant::now());
        press(&mut a, KeyCode::Down);
        let s = screen(&mut a, 200, 24).concat();
        assert!(s.contains("owned"), "{s}");
        assert!(!s.contains(|c: char| c.is_control()), "{s:?}");
    }

    #[test]
    fn text_fits_exactly_even_with_wide_characters() {
        for w in 0..12 {
            assert_eq!(fit("日本語ab日本語", w).width(), w);
            assert_eq!(fit("ab", w).width(), w);
        }
        assert_eq!(bar(0.0, 10), "");
        assert_eq!(bar(0.0001, 10), "▏");
        assert_eq!(bar(1.0, 3), "███");
    }

    #[test]
    fn the_bar_scale_grows_with_the_busiest_program() {
        let mut a = demo();
        assert_eq!(bar_scale(&a.rows), 8.0);
        a.rows.clear();
        assert_eq!(bar_scale(&a.rows), 1.0);
    }
}
