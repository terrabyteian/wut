//! The temperature pane: how hot each part is, how close that is to its limit,
//! which way it is going, and what keeps it busy. Built like the other pane, so
//! that who can read one can read both.

use super::*;
use crate::app::HeatList;
use crate::heat::{degrees, Heat, Part, Trace};
use crate::sys::{Fan, Kind};

/// The ends of every bar and graph here. One scale for all, so that rows compare.
const COLDEST: f64 = 20.0;
const HOTTEST: f64 = 100.0;

fn on_scale(celsius: f64) -> f64 {
    ((celsius - COLDEST) / (HOTTEST - COLDEST)).clamp(0.0, 1.0)
}

/// Room for each column; 0 leaves it out.
struct Columns {
    name: usize,
    bar: usize,
    range: usize,
    limit: usize,
    power: usize,
    past: usize,
}

const NOW: usize = 7;
const GAP: usize = 2;

/// Columns that would be empty from top to bottom are left out.
fn layout(width: usize, parts: &[Part]) -> Columns {
    let mut c = Columns {
        name: 0,
        bar: 8,
        range: 0,
        limit: 0,
        power: 0,
        past: 0,
    };
    let mut left = width.saturating_sub(NOW + 1 + c.bar);
    // The name gets what it needs first, then columns by what they tell.
    c.name = left.min(20);
    left -= c.name;
    let mut take = |want: usize| {
        let fits = left >= want;
        left -= if fits { want } else { 0 };
        if fits {
            want
        } else {
            0
        }
    };
    c.range = take(2 * NOW);
    if parts.iter().any(|p| p.limit.is_some()) {
        c.limit = take(NOW);
    }
    if parts.iter().any(|p| p.watts.is_some()) {
        c.power = take(NOW + 1);
    }
    c.name += take(8);
    c.bar += take(8);
    c.past = take(GAP + 12);
    if c.past > 0 {
        let more = left.min(c.bar.min(14) + HISTORY_ROOM);
        c.bar += more / 4;
        c.past += more - more / 4;
        left -= more;
    }
    c.name += left.min(12);
    c
}

const HISTORY_ROOM: usize = 36;

pub fn draw_pane(f: &mut Buffer, app: &mut App, mut table: Rect) {
    let groups = &app.view.groups;
    let heat = app.view.heat.clone();
    if f.area.width >= SIDE_FROM {
        let side = (f.area.width * 3 / 10).clamp(38, 56);
        table.width -= side + 3;
        let mut side = Rect {
            x: table.right() + 3,
            width: side,
            ..table
        };
        if !heat.fans.is_empty() {
            let fans = (heat.fans.len() as u16 + 2).min(side.height / 2);
            draw_fans(
                f,
                &heat.fans,
                Rect {
                    height: fans,
                    ..side
                },
            );
            side.y += fans;
            side.height -= fans;
        }
        draw_ranking(f, groups, side, Sort::Cpu);
    } else if Shape::of(f.area).tall && table.height >= 20 {
        let mut below = Rect {
            height: table.height * 2 / 5 - 1,
            ..table
        };
        table.height -= below.height + 1;
        below.y = table.bottom() + 1;
        if !heat.fans.is_empty() {
            let height = (heat.fans.len() as u16 + 2).min(below.height / 2);
            draw_fans(f, &heat.fans, Rect { height, ..below });
            below.y += height;
            below.height -= height;
        }
        draw_ranking(f, groups, below, Sort::Cpu);
    } else if table.height >= 8 {
        let width = table.width as usize;
        let mut lines = vec![summary(groups, width, Sort::Cpu)];
        if !heat.fans.is_empty() {
            lines.insert(0, fan_summary(&heat.fans, width));
        }
        table.height -= lines.len() as u16;
        for (i, line) in lines.iter().enumerate() {
            let y = table.bottom() + i as u16;
            put(
                line,
                Rect {
                    y,
                    height: 1,
                    ..table
                },
                f,
            );
        }
    }
    draw_parts(f, &heat, &mut app.heat, table);
}

fn draw_parts(f: &mut Buffer, heat: &Heat, list: &mut HeatList, area: Rect) {
    let c = layout(area.width as usize, &heat.parts);
    let row = |y: u16| Rect {
        y: area.y + y,
        height: 1,
        ..area
    };
    let sensors: usize = heat.parts.iter().map(|p| p.sensors.len()).sum();
    let mut what = format!("Part  ({sensors} sensors)");
    if columns(&what) >= c.name {
        what = "Part".into();
    }
    let right = |text: &str, room: usize| match room {
        0 => String::new(),
        _ => format!("{text:>room$}"),
    };
    let head = [
        fit(&what, c.name),
        right("Now", NOW),
        right(&format!("{COLDEST:.0}–{HOTTEST:.0}°"), c.bar + 1),
        right("Low", c.range / 2),
        right("High", c.range / 2),
        right("Limit", c.limit),
        right("Power", c.power),
        if c.past > 0 {
            format!("  {}", fit("Last 4 minutes", c.past - GAP))
        } else {
            String::new()
        },
    ];
    put(&Line::styled(head.concat(), dim()), row(0), f);

    // What is missing is said in full, below the last part.
    let mut note = match (heat.known, heat.missing) {
        (false, _) => wrap("reading the sensors…", area.width as usize),
        (true, Some(why)) => wrap(why, area.width as usize),
        (true, None) => Vec::new(),
    };
    let rows = list.rows(heat);
    let mut room = area.height.saturating_sub(1) as usize;
    // Whether there are second lines depends on the parts and not on what is
    // open, so that opening one does not change the rest.
    let shape = Shape::of(f.area);
    let more =
        ((shape.narrow || shape.tall) && !heat.parts.is_empty() && room > heat.parts.len() * 2 + 1)
            .then(|| More::new(area.width as usize, &c, &heat.parts));
    let mut y = 1;
    if let Some(more) = &more {
        room -= 1 + heat.parts.len();
        put(&more.head(), row(1), f);
        y = 2;
    }
    if room > note.len() + 2 {
        room -= note.len() + usize::from(!note.is_empty() && !rows.is_empty());
    } else {
        note.clear();
    }
    list.set_page(room, heat);
    for key in rows.iter().skip(list.scroll).take(room) {
        let Some(part) = heat.parts.iter().find(|p| p.name == key.0) else {
            continue;
        };
        let mut line = match &key.1 {
            None => part_row(part, list.is_open(part), &c),
            Some(s) => match part.sensors.iter().find(|(name, _)| name == s) {
                Some((name, trace)) => sensor_row(part, name, trace, &c),
                None => continue,
            },
        };
        if list.selected.as_ref() == Some(key) {
            for s in &mut line.spans {
                s.style = Style::new().add_modifier(Modifier::REVERSED);
            }
        }
        put(&line, row(y), f);
        y += 1;
        if let (Some(more), None) = (&more, &key.1) {
            put(&more.row(part), row(y), f);
            y += 1;
        }
    }
    y += u16::from(!rows.is_empty());
    for text in note {
        put(&Line::styled(text, dim()), row(y), f);
        y += 1;
    }
}

/// What `layout` had no column for, on a second line under each part.
struct More {
    range: bool,
    limit: bool,
    power: bool,
    past: usize,
}

const INDENT: usize = 2;
const RANGE: usize = 9;

impl More {
    fn new(width: usize, c: &Columns, parts: &[Part]) -> Self {
        let mut left = width.saturating_sub(INDENT);
        let mut take = |wanted: bool, room: usize| {
            let fits = wanted && left >= room;
            left -= if fits { room } else { 0 };
            fits
        };
        let range = take(c.range == 0, RANGE);
        let limit = take(c.limit == 0 && parts.iter().any(|p| p.limit.is_some()), NOW);
        let power = take(
            c.power == 0 && parts.iter().any(|p| p.watts.is_some()),
            NOW + 1,
        );
        let past = if c.past == 0 && left >= GAP + 8 {
            left
        } else {
            0
        };
        More {
            range,
            limit,
            power,
            past,
        }
    }

    fn head(&self) -> Line<'static> {
        let mut text = " ".repeat(INDENT);
        if self.range {
            text += &format!("{:<RANGE$}", "Low–High");
        }
        if self.limit {
            text += &format!("{:>NOW$}", "Limit");
        }
        if self.power {
            text += &format!("{:>w$}", "Power", w = NOW + 1);
        }
        if let Some(room) = self.past.checked_sub(GAP) {
            let title = ["Last 4 minutes", "Last 4 min"];
            let title = title.into_iter().find(|t| t.len() <= room);
            text += &format!("  {}", title.unwrap_or("Past"));
        }
        Line::styled(text, dim())
    }

    fn row(&self, p: &Part) -> Line<'static> {
        let mut spans = vec![Span::raw(" ".repeat(INDENT))];
        if self.range {
            let low = format!("{}–", degrees(p.heat.low));
            let high = fit(&degrees(p.heat.high), RANGE - columns(&low));
            spans.push(Span::styled(low, dim()));
            spans.push(match load_color(p.strain(p.heat.high)) {
                Color::Green => Span::raw(high),
                color => Span::from(high).fg(color),
            });
        }
        if self.limit {
            let limit = p.limit.map_or("–".into(), degrees);
            spans.push(Span::styled(format!("{limit:>NOW$}"), dim()));
        }
        if self.power {
            let power = p.watts.map_or("–".into(), watts);
            let style = if p.watts.is_none() {
                dim()
            } else {
                Style::new()
            };
            spans.push(Span::styled(format!("{power:>w$}", w = NOW + 1), style));
        }
        past(&mut spans, p, &p.heat, self.past);
        Line::from(spans)
    }
}

fn part_row(p: &Part, open: bool, c: &Columns) -> Line<'static> {
    // A graphics card's name does not say that it is one.
    let mut name = match p.kind {
        Kind::Cpu if !p.name.contains("CPU") => format!("CPU {}", p.name),
        Kind::Gpu if !p.name.contains("GPU") => format!("GPU {}", p.name),
        _ => p.name.to_string(),
    };
    if let Some(first) = name.get(..1).map(str::to_uppercase) {
        name.replace_range(..1, &first);
    }
    let count = match p.sensors.len() {
        0 | 1 => String::new(),
        n => format!(" ×{n}{}", if open { " ▾" } else { "" }),
    };
    let room = c.name.saturating_sub(columns(&count) + 1);
    if columns(&name) > room {
        name = fit(&name, room);
    }
    let pad = c.name.saturating_sub(columns(&name) + columns(&count));
    let mut spans = vec![
        Span::from(name).bold(),
        Span::styled(format!("{count}{}", " ".repeat(pad)), dim()),
    ];
    figures(&mut spans, p, &p.heat, c);
    if c.limit > 0 {
        let limit = p.limit.map_or("–".into(), degrees);
        spans.push(Span::styled(format!("{limit:>w$}", w = c.limit), dim()));
    }
    if c.power > 0 {
        let style = if p.watts.is_none() {
            dim()
        } else {
            Style::new()
        };
        let power = p.watts.map_or("–".into(), watts);
        spans.push(Span::styled(format!("{power:>w$}", w = c.power), style));
    }
    past(&mut spans, p, &p.heat, c.past);
    Line::from(spans)
}

fn sensor_row(p: &Part, name: &str, trace: &Trace, c: &Columns) -> Line<'static> {
    let text = fit(&format!("  {name}"), c.name.saturating_sub(1)) + " ";
    let speaks = p.heat.now == trace.now;
    let style = if speaks { Style::new() } else { dim() };
    let mut spans = vec![Span::styled(text, style)];
    figures(&mut spans, p, trace, c);
    spans.push(Span::raw(" ".repeat(c.limit + c.power)));
    past(&mut spans, p, trace, c.past);
    Line::from(spans)
}

/// Now, as a number and a bar, and the lowest and highest so far.
fn figures(spans: &mut Vec<Span<'static>>, p: &Part, t: &Trace, c: &Columns) {
    let color = load_color(p.strain(t.now));
    let now = Span::from(format!("{:>NOW$}", degrees(t.now)));
    spans.push(if color == Color::Green {
        now
    } else {
        now.fg(color).bold()
    });
    spans.push(Span::raw(" "));
    spans.push(Span::from(fit(&bar(on_scale(t.now), c.bar), c.bar)).fg(color));
    if c.range > 0 {
        spans.push(Span::styled(format!("{:>NOW$}", degrees(t.low)), dim()));
        let high = Span::from(format!("{:>NOW$}", degrees(t.high)));
        spans.push(match load_color(p.strain(t.high)) {
            Color::Green => high,
            color => high.fg(color),
        });
    }
}

fn past(spans: &mut Vec<Span<'static>>, p: &Part, t: &Trace, room: usize) {
    let Some(room) = room.checked_sub(GAP).filter(|r| *r > 0) else {
        return;
    };
    spans.push(Span::raw(" ".repeat(GAP)));
    // Two readings to a column if there is not one for each: the hotter counts.
    let per = t.past.len().div_ceil(room).max(1);
    let skip = t.past.len() % per;
    let points: Vec<f64> = t.past.iter().skip(skip).copied().collect();
    let points = points
        .chunks(per)
        .map(|c| c.iter().copied().fold(f64::MIN, f64::max));
    spans.extend(
        points.map(|v| Span::from(level(on_scale(v)).to_string()).fg(load_color(p.strain(v)))),
    );
}

pub fn watts(w: f64) -> String {
    if w < 9.95 {
        format!("{w:.1} W")
    } else {
        format!("{w:.0} W")
    }
}

fn fan_speed(fan: &Fan) -> String {
    match (fan.rpm, fan.speed) {
        (Some(0.0), _) | (None, Some(0.0)) => "off".into(),
        (Some(rpm), _) => format!("{rpm:.0} rpm"),
        (None, Some(speed)) => format!("{:.0}%", speed * 100.0),
        (None, None) => "–".into(),
    }
}

fn draw_fans(f: &mut Buffer, fans: &[Fan], area: Rect) {
    put(&Line::from("Fans").bold(), Rect { height: 1, ..area }, f);
    let width = area.width as usize;
    let name_width = (width / 2).min(26);
    let bar_width = width - name_width - 1 - 10;
    let room = area.height.saturating_sub(2) as usize;
    for (i, fan) in fans.iter().take(room).enumerate() {
        let speed = fan_speed(fan);
        let line = Line::from(vec![
            Span::raw(fit(&fan.name, name_width)),
            Span::raw(" "),
            // Without a full speed to compare with there is no bar to draw.
            Span::from(fit(&bar(fan.speed.unwrap_or(0.0), bar_width), bar_width)).fg(FLOW),
            Span::styled(
                format!("{speed:>10}"),
                if speed == "off" { dim() } else { Style::new() },
            ),
        ]);
        let y = area.y + 1 + i as u16;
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
}

fn fan_summary(fans: &[Fan], width: usize) -> Line<'static> {
    let mut spans = vec![Span::from(fit("Fans", 13)).bold()];
    for (i, fan) in fans.iter().enumerate() {
        let name = format!("{}{} ", if i > 0 { "   " } else { "" }, fan.name);
        let speed = fan_speed(fan);
        if total(&spans) + columns(&name) + columns(&speed) > width {
            break;
        }
        spans.push(Span::raw(name));
        spans.push(Span::styled(speed, dim()));
    }
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{demo, screen};
    use super::*;
    use crate::app::Pane;
    use crate::heat::{tests::part, Memory};
    use crate::sys::Sensors;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::Arc;

    fn hot() -> App {
        let mut a = demo();
        let mut memory = Memory::default();
        let mut heat = Heat::default();
        for i in 0..130 {
            let mut gpu = part(Kind::Gpu, "GeForce RTX 4090", Some(90.0), &[("core", 61.0)]);
            gpu.watts = Some(312.0);
            let mut cpu = part(Kind::Cpu, "CPU", None, &[("Tdie", 55.0)]);
            cpu.watts = Some(88.0);
            let ssd = [("composite", 48.0 + f64::from(i % 5)), ("controller", 60.0)];
            let fan = |name: &str, rpm, speed| Fan {
                name: name.into(),
                rpm,
                speed,
            };
            heat = memory.take(
                Sensors {
                    parts: vec![
                        cpu,
                        gpu,
                        part(
                            Kind::Drive,
                            "Samsung SSD 990 PRO with Heatsink 2TB",
                            Some(82.0),
                            &ssd,
                        ),
                    ],
                    fans: vec![
                        fan("GPU fan", Some(1510.0), Some(0.45)),
                        fan("rear", Some(0.0), None),
                    ],
                    watts: Some(431.0),
                    missing: Some("Some sensors here do not let themselves be read."),
                },
                Instant::now(),
            );
        }
        a.view.heat = Arc::new(heat);
        a.pane = Pane::Heat;
        a
    }

    fn press(a: &mut App, code: KeyCode) {
        a.key(KeyEvent::new(code, KeyModifiers::NONE), Instant::now());
    }

    #[test]
    fn draws_at_every_size_in_every_state() {
        for w in [
            0, 1, 30, 36, 40, 45, 60, 72, 80, 100, 119, 120, 150, 185, 300,
        ] {
            for h in [0, 6, 7, 8, 9, 10, 12, 18, 24, 32, 45, 56] {
                let mut a = hot();
                screen(&mut a, w, h);
                press(&mut a, KeyCode::End);
                press(&mut a, KeyCode::Enter);
                screen(&mut a, w, h);
                a.help = true;
                screen(&mut a, w, h);
                a.view.heat = Arc::default();
                a.help = false;
                screen(&mut a, w, h);
            }
        }
    }

    #[test]
    fn the_essentials_survive_80_by_24() {
        let s = screen(&mut hot(), 80, 24).join("\n");
        for want in [
            "Warm, nothing near its limit",
            "GPU GeForce",
            "61°",
            "90°",
            "312 W",
            "431 W",
            "1510 rpm",
            "rear off",
            "do not let themselves",
            "Most CPU",
            "t usage",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
    }

    #[test]
    fn a_tall_screen_has_a_second_line_for_what_has_no_column() {
        let mut a = hot();
        let s = screen(&mut a, 42, 45);
        let at = s.iter().position(|l| l.contains("GPU GeForce")).unwrap();
        for want in ["61°–61°", "90°", "312 W", "▅▅▅"] {
            assert!(s[at + 1].contains(want), "no {want:?} in\n{}", s.join("\n"));
        }
        // Opening a part lists its sensors below that line, whole or not at all.
        press(&mut a, KeyCode::End);
        press(&mut a, KeyCode::Enter);
        let s = screen(&mut a, 42, 45).join("\n");
        for want in ["composite", "controller", "312 W", "1510 rpm", "Most CPU"] {
            assert!(s.contains(want), "no {want:?} in\n{s}");
        }
    }

    #[test]
    fn a_limit_nobody_tells_is_a_dash() {
        let s = screen(&mut hot(), 150, 30);
        let cpu = s.iter().find(|l| l.contains("88 W")).unwrap();
        assert_eq!(cpu.matches('–').count(), 1, "{cpu}");
        assert!(cpu.contains("55°"));
    }

    #[test]
    fn columns_line_up_at_every_width() {
        for w in 40..260 {
            let c = layout(w, &hot().view.heat.parts);
            let used = c.name + NOW + 1 + c.bar + c.range + c.limit + c.power + c.past;
            assert!(
                used <= w && c.name >= 20.min(w.saturating_sub(16)),
                "{used} of {w}"
            );
            let mut a = hot();
            press(&mut a, KeyCode::End);
            press(&mut a, KeyCode::Enter);
            let lines = screen(&mut a, w as u16, 30);
            let ends = |what: &str| {
                let l = lines.iter().find(|l| l.contains(what));
                let l = l.unwrap_or_else(|| panic!("no {what:?} at {w} in\n{}", lines.join("\n")));
                l.chars().take_while(|c| *c != '°').count()
            };
            // The first ° of a row is that of "now".
            assert_eq!(ends("GPU Ge"), ends("  controller"), "at {w}");
        }
    }

    #[test]
    fn sentences_are_broken_between_words() {
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("incomprehensible", 7), ["incompr", "ehensib", "le"]);
    }
}
