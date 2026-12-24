//! The usage pane, and what it shares with the temperature pane (`heat`). Top to bottom: the answer in words, the machine, then who
//! is responsible, with memory and disk ranked alongside CPU so there is no
//! need to re-sort to see them.
//!
//! Colors come from the terminal's own palette, so light and dark themes both
//! work. Green/yellow/red only ever mean "how close to a limit"; quantities
//! that have no limit use other colors.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph, Widget};
use unicode_width::UnicodeWidthChar;

use crate::app::{App, Pane, Row, Sort, IDLE};
use crate::format::{bytes, decimal, duration, percent};
use crate::heat::degrees;
use crate::model::{Group, Tone};
use crate::screen::{columns, put};
use crate::sys::{Pressure, WORDS};

mod heat;
use heat::watts;

const APPS: Color = Color::Blue;
const WIRED: Color = Color::Cyan;
const COMPRESSED: Color = Color::Magenta;
const FLOW: Color = Color::Cyan;

const LABEL: usize = 9;
/// Below this width the memory and disk rankings become one-line summaries.
const SIDE_FROM: u16 = 120;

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
    if area.width < 40 || area.height < 8 {
        "wut needs at least 40×8".render(area, f);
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

    put(&title(app, inner.width as usize), row(0), f);

    let mut meters = meters(app, inner.width as usize);
    if area.height < 18 {
        meters.truncate(2);
    }
    let mut y = 2;
    for m in meters {
        put(&m, row(y), f);
        y += 1;
    }
    y += 1;

    let bottom = area.height - 1;
    put(&footer(app, inner.width as usize), row(bottom), f);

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
    if app.selected.is_some() && table.height > 4 {
        table.height -= 1;
        put(
            &selection(app, inner.width as usize),
            row(table.bottom()),
            f,
        );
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
        let disk = side.height * 2 / 5;
        draw_ranking(
            f,
            groups,
            Rect {
                height: side.height - disk,
                ..side
            },
            Sort::Memory,
        );
        draw_ranking(
            f,
            groups,
            Rect {
                y: side.bottom() - disk,
                height: disk,
                ..side
            },
            Sort::Disk,
        );
    } else if table.height >= 10 {
        table.height -= 2;
        for (i, what) in [Sort::Memory, Sort::Disk].into_iter().enumerate() {
            put(
                &summary(groups, inner.width as usize, what),
                row(table.bottom() + i as u16),
                f,
            );
        }
    }
    draw_table(f, app, table);

    if app.help {
        draw_help(f, app);
    } else if app.confirm.is_some() {
        draw_confirm(f, app);
    }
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

fn title(app: &App, width: usize) -> Line<'static> {
    let mut spans = vec![Span::from(" wut ").reversed().bold(), Span::raw("  ")];
    let own;
    let verdict = match app.pane {
        Pane::Usage => &app.view.verdict,
        Pane::Heat => {
            own = app.view.heat.verdict(&app.view.groups);
            &own
        }
    };
    for (i, r) in verdict.iter().enumerate() {
        let mut text = r.text.clone();
        if i == 0 {
            // The first remark starts the sentence, unless it is a name.
            if let Some(rest) = text.strip_prefix("memory") {
                text = format!("Memory{rest}");
            }
        } else {
            spans.push(Span::styled("  ·  ", dim()));
        }
        spans.push(match r.tone {
            Tone::Calm => Span::raw(text),
            Tone::Notice => Span::from(text).yellow().bold(),
            Tone::Alarm => Span::from(text).red().bold(),
        });
    }
    if verdict.is_empty() && app.view.verdict.is_empty() {
        spans.push(Span::styled("measuring…", dim()));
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

fn meters(app: &App, width: usize) -> Vec<Line<'static>> {
    let v = &app.view;
    let bar_width = if width >= 118 {
        30
    } else {
        22.min(width.saturating_sub(LABEL + 7))
    };
    let gauge = 6 + 1 + bar_width;
    // Detail needs room for named core groups before history is worth showing.
    let spare = width.saturating_sub(LABEL + gauge + 2 + 66 + 2);
    let history = if spare >= 20 { spare.min(60) } else { 0 };
    let detail =
        width.saturating_sub(LABEL + gauge + 2 + if history > 0 { history + 2 } else { 0 });

    let line = |label: &str,
                gauge_spans: Vec<Span<'static>>,
                details: Vec<Vec<Span<'static>>>,
                past: Vec<Span<'static>>| {
        let mut spans = vec![Span::from(fit(label, LABEL)).bold()];
        let pad = gauge.saturating_sub(total(&gauge_spans)) + 2;
        spans.extend(gauge_spans);
        spans.push(Span::raw(" ".repeat(pad)));
        // Whole pieces or nothing: half a number is worse than none.
        let mut used = 0;
        for d in details {
            let w = total(&d);
            if used + w > detail {
                break;
            }
            used += w;
            spans.extend(d);
        }
        if history > 0 {
            spans.push(Span::raw(" ".repeat(detail - used + 2)));
            spans.extend(past);
        }
        Line::from(spans)
    };
    let full = |fraction: f64, parts: Vec<(f64, Color)>| {
        let mut spans = vec![Span::from(format!("{:>4.0}%  ", fraction * 100.0)).bold()];
        let mut used = 0;
        for (i, (part, color)) in parts.iter().enumerate() {
            // Only the last part gets a fractional edge; the others butt together.
            let text = if i + 1 == parts.len() {
                let end: f64 = parts.iter().map(|p| p.0).sum();
                bar(end - used as f64 / bar_width as f64, bar_width - used)
            } else {
                "█".repeat(((part * bar_width as f64).round() as usize).min(bar_width - used))
            };
            used += columns(&text);
            spans.push(Span::from(text).fg(*color));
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
    if named {
        let parts = [(m.app, APPS), (m.wired, WIRED), (m.compressed, COMPRESSED)];
        for (name, (n, color)) in WORDS.memory_parts.into_iter().zip(parts) {
            if n == 0 {
                continue;
            }
            memory.push(vec![Span::from(format!("  {name} {}", bytes(n))).fg(color)]);
        }
    } else {
        memory.push(vec![Span::styled(
            format!("  {} available", bytes(m.available())),
            dim(),
        )]);
    }

    let flow = |names: [&str; 2], rates: Option<(f64, f64)>| {
        let half = gauge / 2;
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
    let mut disk_detail = Vec::new();
    if let Some((free, total)) = v.space {
        let text = format!("{} free of {}", decimal(free as f64), decimal(total as f64));
        disk_detail.push(vec![Span::raw(text)]);
    }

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
            disk_detail,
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
                vec![vec![Span::styled(
                    format!("whole machine, peak {}", watts(most)),
                    dim(),
                )]],
                past(&v.heat.watts_past, most, |_| FLOW),
            ));
        }
    }
    all
}

// ── Who is responsible ──

struct Columns {
    name: usize,
    bar: usize,
    user: usize,
    detail: usize,
}

const FIXED: usize = 8 + 1 + 2 + 8 + 2 + 8 + 2 + 6;

fn layout(width: usize) -> Columns {
    let bar = (width / 7).clamp(6, 18);
    let user = if width >= 105 { 15 } else { 0 };
    let rest = width.saturating_sub(FIXED + bar + user);
    let name = rest.min(34);
    let detail = rest - name;
    // A sliver of detail is noise; a longer bar is a more precise one.
    if detail < 22 {
        Columns {
            name,
            bar: bar + detail,
            user,
            detail: 0,
        }
    } else {
        Columns {
            name,
            bar,
            user,
            detail: detail - 2,
        }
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
    let c = layout(area.width as usize);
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
        format!("{what} matching “{}”", app.filter)
    };
    let cores = if scale == 1.0 {
        "= 1 core".into()
    } else {
        format!("= {scale:.0} cores")
    };
    let mut spans = vec![
        head(fit(&what, c.name), None),
        head(format!("{:>8}", "CPU"), Some(Sort::Cpu)),
        head(format!(" {:>w$}", cores, w = c.bar), None),
        head(format!("  {:>8}", "Memory"), Some(Sort::Memory)),
        head(format!("  {:>8}", "Disk"), Some(Sort::Disk)),
        head(format!("  {:>6}", "PID"), None),
    ];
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
            let count = format!(" ×{n}{}", if row.open { " ▾" } else { "" });
            let room = c.name.saturating_sub(columns(&count) + 1);
            let shown = if columns(&row.name) > room {
                fit(&row.name, room)
            } else {
                row.name.to_string()
            };
            vec![Span::raw(shown), Span::styled(count, dim())]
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
    let bar_text = if idle {
        String::new()
    } else {
        bar(cpu / scale, c.bar)
    };
    let quiet = |known: bool, small: bool| if !known || small { dim() } else { Style::new() };
    let memory = row.memory.map_or("–".into(), bytes);
    let disk = match row.disk {
        None => "–".into(),
        Some(d) if d < 1000.0 => "0".into(),
        Some(d) => format!("{}/s", decimal(d)),
    };

    let mut spans = name;
    spans.push(Span::styled(format!("{cpu_text:>8}"), cpu_style));
    spans.push(Span::raw(" "));
    spans.push(Span::from(fit(&bar_text, c.bar)).fg(load_color(cpu)));
    spans.push(Span::styled(
        format!("  {memory:>8}"),
        quiet(row.memory.is_some(), row.memory.unwrap_or(0) < 100 << 20),
    ));
    spans.push(Span::styled(
        format!("  {disk:>8}"),
        quiet(row.disk.is_some(), row.disk.unwrap_or(0.0) < 1000.0),
    ));
    let pid = row.pid.map_or(String::new(), |p| p.to_string());
    spans.push(Span::styled(format!("  {pid:>6}"), dim()));
    if c.user > 0 {
        spans.push(Span::styled(
            format!("  {}", fit(&row.user, c.user - 2)),
            dim(),
        ));
    }
    if c.detail > 0 {
        spans.push(Span::styled(
            format!("  {}", fit(&row.detail.to_string(), c.detail)),
            dim(),
        ));
    }
    Line::from(spans)
}

/// Apps by one resource, largest first, as `(name, amount)`.
fn ranking(groups: &[Group], by: Sort, room: usize) -> Vec<(&str, f64)> {
    let amount = |g: &Group| match by {
        Sort::Disk => g.disk.filter(|d| *d >= 1000.0),
        Sort::Cpu => g.cpu.filter(|c| *c >= IDLE),
        _ => g.memory.map(|m| m as f64),
    };
    let mut all: Vec<_> = groups
        .iter()
        .filter_map(|g| Some((&*g.name, amount(g)?)))
        .collect();
    let order = |a: &(&str, f64), b: &(&str, f64)| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0));
    if room < all.len() {
        all.select_nth_unstable_by(room, order);
        all.truncate(room);
    }
    all.sort_unstable_by(order);
    all
}

fn amount_text(by: Sort, amount: f64) -> String {
    match by {
        Sort::Disk => format!("{}/s", decimal(amount)),
        Sort::Cpu => percent(amount),
        _ => bytes(amount as u64),
    }
}

fn ranking_title(by: Sort) -> &'static str {
    match by {
        Sort::Disk => "Most disk",
        Sort::Cpu => "Most CPU",
        _ => "Most memory",
    }
}

fn draw_ranking(f: &mut Buffer, groups: &[Group], area: Rect, by: Sort) {
    let head = Line::from(ranking_title(by)).bold();
    put(&head, Rect { height: 1, ..area }, f);

    // The last line stays empty to separate the lists.
    let room = area.height.saturating_sub(2) as usize;
    let rows = ranking(groups, by, room);
    let largest = rows.first().map_or(1.0, |r| r.1);
    let width = area.width as usize;
    let name_width = (width / 2).min(26);
    let bar_width = width - name_width - 1 - 10;
    let color = if by == Sort::Memory { APPS } else { FLOW };
    if rows.is_empty() {
        let at = Rect {
            y: area.y + 1,
            height: 1,
            ..area
        };
        put(&Line::styled("nobody right now", dim()), at, f);
    }
    for (i, (name, amount)) in rows.into_iter().enumerate() {
        let text = amount_text(by, amount);
        let line = Line::from(vec![
            Span::raw(fit(name, name_width)),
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

/// The ranking as one line, for terminals too narrow for a second column.
fn summary(groups: &[Group], width: usize, by: Sort) -> Line<'static> {
    let mut spans = vec![Span::from(fit(ranking_title(by), 13)).bold()];
    let rows = ranking(groups, by, width / 8);
    if rows.is_empty() {
        spans.push(Span::styled("nobody right now", dim()));
    }
    for (i, (name, amount)) in rows.into_iter().enumerate() {
        let text = amount_text(by, amount);
        let name = format!("{}{name} ", if i > 0 { "   " } else { "" });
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
fn selection(app: &App, width: usize) -> Line<'static> {
    let Some(p) = app.selected_proc() else {
        return Line::styled("the selected process has exited", dim());
    };
    let id = &p.identity;
    if p.estimated {
        let text = "CPU time used by processes that started and finished between two refreshes";
        return Line::from(fit(text, width));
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
    Line::from(fit(&text, width))
}

fn footer(app: &App, width: usize) -> Line<'static> {
    if app.typing {
        return Line::from(vec![
            Span::from("filter: ").bold(),
            Span::raw(app.filter.clone()),
            Span::from(" ").reversed(),
            Span::styled("   enter keep · esc clear", dim()),
        ]);
    }
    if let Some(n) = app.notice(Instant::now()) {
        return Line::from(Span::from(fit(n, width)).yellow());
    }
    let pause = if app.paused { "resume" } else { "pause" };
    let heat = [
        ("q", "quit"),
        ("t", "usage"),
        ("?", "help"),
        ("↑↓", "select"),
        ("enter", "every sensor"),
        ("r", "reset low and high"),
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
        ("c m d", "rank by cpu, memory, disk"),
        ("a", if app.flat { "by app" } else { "every process" }),
        ("space", pause),
        ("+ -", "speed"),
    ];
    let keys = match app.pane {
        Pane::Usage => &usage[..],
        Pane::Heat => &heat[..],
    };
    let mut spans = Vec::new();
    for (key, what) in keys {
        if total(&spans) + columns(key) + columns(what) + 4 > width {
            break;
        }
        spans.push(Span::from(*key).bold());
        spans.push(Span::styled(format!(" {what}   "), dim()));
    }
    Line::from(spans)
}

// ── Dialogs ──

fn dialog(f: &mut Buffer, title: &'static str, lines: Vec<Line<'static>>) {
    let area = f.area;
    let width = (lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 6).min(area.width);
    let height = (lines.len() as u16 + 4).min(area.height);
    let at = Rect {
        x: (area.width - width) / 2,
        y: (area.height - height) / 2,
        width,
        height,
    };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(Span::from(format!(" {title} ")).bold())
        .padding(Padding::symmetric(2, 1));
    Clear.render(at, f);
    Paragraph::new(lines).block(block).render(at, f);
}

fn draw_confirm(f: &mut Buffer, app: &App) {
    let Some(c) = &app.confirm else { return };
    let who = match c.targets.as_slice() {
        [one] => format!("{} (pid {})", c.name, one.pid),
        many => format!("all {} processes of {}", many.len(), c.name),
    };
    let choice = |key: &'static str, what: &'static str| {
        Line::from(vec![Span::from(fit(key, 11)).bold(), Span::raw(what)])
    };
    dialog(
        f,
        "Stop",
        vec![
            Line::from(vec![
                Span::raw("Stop "),
                Span::from(who).bold(),
                Span::raw("?"),
            ]),
            Line::default(),
            choice("y", "ask it to quit"),
            choice("f", "force it, losing unsaved work"),
            choice("any other", "leave it running"),
        ],
    );
}

fn draw_help(f: &mut Buffer, app: &App) {
    let item = |key: &'static str, what: &'static str| {
        Line::from(vec![Span::from(fit(key, 13)).bold(), Span::raw(what)])
    };
    if app.pane == Pane::Heat {
        let lines = vec![
            item("Now", "the sensor closest to its limit, or the hottest one"),
            item("Low, High", "since wut started, or since you pressed r"),
            item(
                "Limit",
                "where the part slows down or shuts off, if it says",
            ),
            item(
                "Colors",
                "how close that is; without a limit, what is usual",
            ),
            item("Power", "what the part draws"),
            item("–", "unknown: the system will not say"),
            Line::default(),
            item("↑ ↓  j k", "select"),
            item("enter  ← →", "show or hide every sensor of a part"),
            item("r", "start low and high again from now"),
            item("t  tab", "back to who is using what"),
            item("space", "freeze the screen"),
        ];
        return dialog(f, "Help", lines);
    }
    let mut lines = vec![
        item("100% CPU", "one core kept busy; a program can use several"),
        item("CPU, disk", "averages over the last second"),
        item("Memory", WORDS.process_memory),
        item("~", "estimated: CPU time that no visible process used"),
        item("–", "unknown: the system will not say without sudo"),
        Line::default(),
        item("↑ ↓  j k", "select, and hold rows still"),
        item("enter  ← →", "open or close an app's processes"),
        item("x", "stop the selection (asks first)"),
        item("/", "filter by name, arguments, user or pid"),
        item("c  m  d", "rank by CPU, memory or disk"),
        item("a", "one row per app, or per process"),
        item("t  tab", "temperatures, fans and power"),
        item("space", "freeze the screen"),
        item("+  -", "refresh faster or slower"),
        item("esc", "drop the selection, then the filter"),
    ];
    if !app.host.is_root {
        lines.push(Line::default());
        lines.push(Line::styled(WORDS.root_hint, dim()));
    }
    dialog(f, "Help", lines);
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::app::tests::{host, proc};
    use crate::model::{Remark, View};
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
        procs[3].cpu = None;
        procs[3].memory = None;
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
        for w in [0, 1, 20, 40, 60, 80, 100, 119, 120, 150, 185, 300] {
            for h in [0, 1, 7, 8, 12, 18, 24, 56, 100] {
                let mut a = demo();
                screen(&mut a, w, h);
                a.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
                screen(&mut a, w, h);
                a.key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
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

    #[test]
    fn unknown_is_a_dash_and_never_zero() {
        let mut p = proc(1, "secret", 0.0, 0);
        (p.cpu, p.memory, p.disk) = (None, None, None);
        let mut a = App::new(host(), 250);
        a.update(View::of(vec![p]), Instant::now());
        let s = screen(&mut a, 100, 24);
        let row = s.iter().find(|l| l.contains("secret")).unwrap();
        assert_eq!(row.matches('–').count(), 3, "{row}");
        for label in ["Disk ", "Network"] {
            let row = s.iter().find(|l| l.contains(label)).unwrap();
            assert_eq!(row.matches('–').count(), 2, "{row}");
        }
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
        a.key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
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
