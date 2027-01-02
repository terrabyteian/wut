//! The monitor on the screen. What is the same for all panels is here: boxes, graphs,
//! meters, and a pen to write with.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthChar;

use super::layout::{self, Layout};
use super::past::Past;
use super::{card_part, Command, Monitor, Seen};
use crate::screen::{columns, is_plain};
use crate::settings::{Look, Symbols};
use crate::theme::{at, Gradient, Theme};

mod card;
mod cpu;
mod dialog;
mod memory;
mod network;
mod processes;

pub use card::lines as card_lines;

/// Everything, or that there is not enough room for it.
pub fn draw(to: &mut Buffer, m: &mut Monitor, seen: Seen) {
    let area = to.area;
    let contents = m.contents(seen);
    let layout = Layout::of(area, &m.look.settings, &contents);
    m.layout = layout.unwrap_or_default();
    if let Some(area) = m.layout.processes {
        m.list.resize(area.height);
    }
    // What is done next is done to who is on the selected line now.
    let selected = m.list.selected_item();
    m.list.target = selected.map(|i| (i.key, i.identity.comm.clone()));

    let mut c = Canvas::new(to, &m.look);
    c.clear(area);
    let l = &m.layout;
    if let Some(p) = &l.cpu {
        cpu::draw(&mut c, m, p, seen);
    }
    for (n, panel, inside) in &l.cards {
        card::draw(&mut c, m, *n, *panel, *inside, seen);
    }
    if let Some(p) = &l.memory {
        memory::draw(&mut c, m, p, seen);
    }
    if let Some(p) = &l.network {
        network::draw(&mut c, m, p);
    }
    if let Some(p) = l.processes {
        processes::draw(&mut c, m, p, seen);
    }
    if *l == Layout::default() {
        no_room(&mut c, layout::least(&m.look.settings, &contents));
    }
    if let Some(open) = &m.open {
        // Nothing else can be clicked on meanwhile, and it does not look like it.
        c.buttons.clear();
        c.fade(area);
        dialog::draw(&mut c, m, open);
    }
    (m.buttons, m.clock_area) = (c.buttons, c.clock);
}

/// Only the clock, on a part of the screen that is just as large.
pub fn draw_clock(to: &mut Buffer, m: &Monitor) {
    let area = to.area;
    let mut c = Canvas::new(to, &m.look);
    c.clear(area);
    let title = c.theme.title;
    c.pen(area.x, area.y).bold().color(title).text(&m.clock);
}

/// The same words as in btop, and a way out.
fn no_room(c: &mut Canvas, (width, height): (u16, u16)) {
    let (t, area) = (c.theme, c.to.area);
    let middle = (area.height / 2).saturating_sub(2);
    let center = |c: &mut Canvas, y, words: &[(String, Color)]| {
        let long: usize = words.iter().map(|(w, _)| columns(w)).sum();
        let mut pen = c.pen((area.width.saturating_sub(long as u16)) / 2, y);
        pen.bold();
        words.iter().for_each(|(w, color)| {
            pen.color(*color).text(w);
        });
    };
    if width == 0 {
        center(c, middle, &[("No boxes shown!".into(), t.text)]);
        center(
            c,
            middle + 1,
            &[
                ("1, 2, 3, 4, 5".into(), t.key),
                (" show them".into(), t.text),
            ],
        );
        return;
    }
    let good = |is: bool| if is { t.cpu[0] } else { t.cpu[100] };
    let plain = |text: &str| (text.to_string(), t.text);
    center(c, middle, &[plain("Terminal size too small:")]);
    let now = [
        plain("Width = "),
        (area.width.to_string(), good(area.width >= width)),
        plain(" Height = "),
        (area.height.to_string(), good(area.height >= height)),
    ];
    center(c, middle + 1, &now);
    center(c, middle + 3, &[plain("Needed for current config:")]);
    center(
        c,
        middle + 4,
        &[plain(&format!("Width = {width} Height = {height}"))],
    );
    center(
        c,
        middle + 6,
        &[("tab".into(), t.key), plain(" shows apps instead")],
    );
}

/// Lines of a box, its corners round or not.
const ROUND: [&str; 4] = ["╭", "╮", "╰", "╯"];
const SQUARE: [&str; 4] = ["┌", "┐", "└", "┘"];
/// How a line is opened for words, when it is above a box and when it is below.
const ABOVE: [&str; 2] = ["┐", "┌"];
const BELOW: [&str; 2] = ["┘", "└"];

pub struct Canvas<'a> {
    pub to: &'a mut Buffer,
    pub theme: &'a Theme,
    pub rounded: bool,
    /// What can be clicked on.
    pub buttons: Vec<(Rect, Command)>,
    /// Where the clock is.
    pub clock: Option<Rect>,
}

/// Writes along one line.
pub struct Pen<'a> {
    to: &'a mut Buffer,
    pub x: u16,
    y: u16,
    /// Nothing is written from here on.
    end: u16,
    style: Style,
}

/// As much of a text as fits in `width` columns.
pub fn cut(text: &str, width: usize) -> &str {
    let mut room = width;
    for (at, c) in text.char_indices() {
        let wide = if is_plain(c) {
            1
        } else {
            c.width().unwrap_or(0)
        };
        if wide > room {
            return &text[..at];
        }
        room -= wide;
    }
    text
}

impl Pen<'_> {
    pub fn color(&mut self, color: Color) -> &mut Self {
        self.style.fg = Some(color);
        self
    }
    pub fn on(&mut self, background: Color) -> &mut Self {
        self.style.bg = Some(background);
        self
    }
    pub fn bold(&mut self) -> &mut Self {
        self.style.add_modifier = Modifier::BOLD;
        self
    }
    pub fn bold_if(&mut self, bold: bool) -> &mut Self {
        if bold {
            self.bold()
        } else {
            self.thin()
        }
    }
    pub fn thin(&mut self) -> &mut Self {
        self.style.add_modifier = Modifier::empty();
        self
    }
    pub fn underlined_if(&mut self, underlined: bool) -> &mut Self {
        self.style
            .add_modifier
            .set(Modifier::UNDERLINED, underlined);
        self
    }
    /// Keeps away from what is at `end` and to the right of it.
    pub fn until(&mut self, end: u16) -> &mut Self {
        self.end = self.end.min(end);
        self
    }
    pub fn skip(&mut self, n: u16) -> &mut Self {
        self.x = self.x.saturating_add(n);
        self
    }

    pub fn text(&mut self, text: &str) -> &mut Self {
        let end = self.end;
        if self.y >= self.to.area.bottom() {
            return self;
        }
        if text.chars().all(is_plain) {
            for c in text.chars() {
                if self.x < end {
                    self.to[(self.x, self.y)].set_char(c).set_style(self.style);
                }
                self.x = self.x.saturating_add(1);
            }
        } else if self.x < end {
            let room = usize::from(end - self.x);
            (self.x, _) = self.to.set_stringn(self.x, self.y, text, room, self.style);
        }
        self
    }

    /// Beginning at the left of `width` columns, and blank after that.
    pub fn left(&mut self, text: &str, width: usize) -> &mut Self {
        let end = self.x.saturating_add(width as u16);
        self.text(cut(text, width));
        self.repeat(" ", end.saturating_sub(self.x))
    }

    /// Ending at the right of `width` columns. What is too long begins at the left, and
    /// its end is missing.
    pub fn right(&mut self, text: &str, width: usize) -> &mut Self {
        let text = cut(text, width);
        self.repeat(" ", (width - columns(text)) as u16).text(text)
    }

    pub fn center(&mut self, text: &str, width: usize) -> &mut Self {
        let text = cut(text, width);
        let blank = width - columns(text);
        self.repeat(" ", blank.div_ceil(2) as u16);
        self.text(text).repeat(" ", (blank / 2) as u16)
    }

    /// What goes inside a line: blanks are where the line shows.
    pub fn in_line(&mut self, text: &str) -> &mut Self {
        for c in text.chars() {
            if c == ' ' {
                self.skip(1);
            } else {
                self.text(c.encode_utf8(&mut [0; 4]));
            }
        }
        self
    }

    pub fn repeat(&mut self, symbol: &str, n: u16) -> &mut Self {
        let end = self.x.saturating_add(n);
        for x in self.x..end.min(self.end) {
            if self.y < self.to.area.bottom() {
                self.to[(x, self.y)]
                    .set_symbol(symbol)
                    .set_style(self.style);
            }
        }
        self.x = end;
        self
    }

    /// `percent` of a row of squares, in the colors from 0 to there.
    pub fn meter(&mut self, percent: f64, width: u16, colors: &Gradient, rest: Color) -> &mut Self {
        let percent = percent.clamp(0.0, 100.0).round();
        for i in 1..=width {
            let reached = (f64::from(i) * 100.0 / f64::from(width)).round();
            let color = if percent >= reached {
                at(colors, reached)
            } else {
                rest
            };
            self.color(color).text("■");
        }
        self
    }

    /// A graph of one line, on a line of the color `rest`.
    pub fn graph(&mut self, width: u16, past: &Past, g: Graph, rest: Color) -> &mut Self {
        let mut flat = [0; 4];
        let flat = symbol(g.symbols, false, 1, 1).encode_utf8(&mut flat);
        let x = self.x;
        self.color(rest).repeat(flat, width);
        let room = self.end.saturating_sub(x).min(width);
        // What does not fit is missing on the left, where it is oldest.
        graph(self.to, Rect::new(x, self.y, room, 1), past, g);
        self
    }
}

/// The titles of a box.
#[derive(Clone, Copy, Default)]
pub struct Titles<'a> {
    pub top: &'a str,
    pub bottom: &'a str,
    /// The key that shows and hides it.
    pub number: Option<usize>,
}

const SUPERSCRIPT: [&str; 10] = ["⁰", "¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"];

impl<'a> Canvas<'a> {
    fn new(to: &'a mut Buffer, look: &'a Look) -> Self {
        Canvas {
            to,
            theme: &look.theme,
            rounded: look.settings.rounded,
            buttons: Vec::new(),
            clock: None,
        }
    }

    pub fn pen(&mut self, x: u16, y: u16) -> Pen<'_> {
        Pen {
            end: self.to.area.right(),
            to: self.to,
            x,
            y,
            style: Style::new().fg(self.theme.text),
        }
    }

    pub fn clear(&mut self, area: Rect) {
        let plain = Style::new().fg(self.theme.text).bg(self.theme.background);
        for p in area.intersection(self.to.area).positions() {
            let cell = &mut self.to[p];
            cell.reset();
            cell.set_style(plain);
        }
    }

    /// Leaves what is there, but as if it was not in use.
    fn fade(&mut self, area: Rect) {
        let (fg, bg) = (self.theme.inactive, self.theme.background);
        let faded = Style::reset().fg(fg).bg(bg);
        self.to.set_style(area, faded);
    }

    /// The outline of a box, with nothing in it changed.
    pub fn frame(&mut self, area: Rect, color: Color, titles: Titles) {
        if area.width < 2 || area.height < 2 {
            return;
        }
        let [left_up, right_up, left_down, right_down] = if self.rounded { ROUND } else { SQUARE };
        let (right, bottom) = (area.right() - 1, area.bottom() - 1);
        for (y, left, end) in [(area.y, left_up, right_up), (bottom, left_down, right_down)] {
            let mut pen = self.pen(area.x, y);
            pen.color(color).text(left);
            pen.repeat("─", area.width - 2).text(end);
        }
        for y in area.y + 1..bottom {
            self.pen(area.x, y).color(color).text("│");
            self.pen(right, y).color(color).text("│");
        }
        let (title, key) = (self.theme.title, self.theme.key);
        let number = titles.number.map_or("", |n| SUPERSCRIPT[n % 10]);
        if !titles.top.is_empty() {
            let words = [(number, key), (titles.top, title)];
            self.gap((area.x + 2, area.y), color, ABOVE, &words, true);
        }
        if !titles.bottom.is_empty() {
            let words = [(number, key), (titles.bottom, title)];
            self.gap((area.x + 2, bottom), color, BELOW, &words, true);
        }
    }

    /// Words where the line of a box is open. Returns where they end.
    pub fn gap(
        &mut self,
        (x, y): (u16, u16),
        line: Color,
        ends: [&str; 2],
        words: &[(&str, Color)],
        bold: bool,
    ) -> u16 {
        let mut pen = self.pen(x, y);
        pen.color(line).text(ends[0]).bold_if(bold);
        for (word, color) in words {
            pen.color(*color).text(word);
        }
        pen.thin().color(line).text(ends[1]);
        pen.x
    }

    /// The same for words that stand for a key. Without a command there is nothing for it
    /// to do right now.
    pub fn button(
        &mut self,
        at: (u16, u16),
        line: Color,
        ends: [&str; 2],
        words: &[(&str, Color)],
        bold: bool,
        command: impl Into<Option<Command>>,
    ) -> u16 {
        let end = self.gap(at, line, ends, words, bold);
        if let Some(command) = command.into() {
            let (x, y) = at;
            let words = Rect::new(x + 1, y, end.saturating_sub(x + 2), 1);
            self.buttons.push((words, command));
        }
        end
    }

    pub fn graph(&mut self, area: Rect, past: &Past, g: Graph) {
        graph(self.to, area, past, g);
    }
}

fn graph(to: &mut Buffer, area: Rect, past: &Past, g: Graph) {
    for column in 0..area.width {
        let from_right = usize::from(area.width - 1 - column);
        let Some((before, now)) = past.pair(from_right, g.symbols != Symbols::Shade) else {
            continue;
        };
        let (before, now) = (g.percent(before), g.percent(now));
        for line in 0..area.height {
            // Counted from where it is 0.
            let level = if g.down { line } else { area.height - 1 - line };
            let (a, b) = (
                g.dots(before, level, area.height),
                g.dots(now, level, area.height),
            );
            if a + b == 0 {
                continue;
            }
            let color = match g.colors {
                Colors::One(color) => color,
                Colors::Of(colors) if area.height == 1 => at(colors, before.max(now)),
                Colors::Of(colors) if g.down => {
                    colors[usize::from(line + 1) * 100 / usize::from(area.height)]
                }
                Colors::Of(colors) => {
                    colors[100 - usize::from(line) * 100 / usize::from(area.height)]
                }
            };
            let (x, y) = (area.x + column, area.y + line);
            if let Some(cell) = to.cell_mut((x, y)) {
                cell.set_char(symbol(g.symbols, g.down, a, b)).set_fg(color);
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum Colors<'a> {
    One(Color),
    /// By line, or by value if there is only one line.
    Of(&'a Gradient),
}

#[derive(Clone, Copy)]
pub struct Graph<'a> {
    pub symbols: Symbols,
    pub colors: Colors<'a>,
    /// It hangs from the top.
    pub down: bool,
    /// Nothing is drawn as a line, and not left out.
    pub floor: bool,
    /// The value at the top of it.
    pub full: f64,
    /// Taken off every value, so that what never gets close to 0 makes use of the room.
    pub less: f64,
}

impl<'a> Graph<'a> {
    pub fn new(symbols: Symbols, colors: Colors<'a>) -> Self {
        Graph {
            symbols,
            colors,
            down: false,
            floor: false,
            full: 100.0,
            less: 0.0,
        }
    }

    fn percent(&self, value: f64) -> f64 {
        ((value - self.less) * 100.0 / self.full.max(1e-9))
            .clamp(0.0, 100.0)
            .trunc()
    }

    /// How many of the four dots of a line that is the `level`th of `height` are set.
    fn dots(&self, percent: f64, level: u16, height: u16) -> u8 {
        let edge = |level: u16| (100.0 * f64::from(level) / f64::from(height)).round();
        let (low, high) = (edge(level), edge(level + 1));
        let least = if self.floor && level == 0 { 1.0 } else { 0.0 };
        if percent >= high {
            return 4;
        }
        if percent <= low {
            return least as u8;
        }
        // Rounded up rather than down: something is not nothing.
        let up = if height == 1 { 0.3 } else { 0.1 };
        let dots = (percent - low) * 4.0 / (high - low) + up;
        dots.round().clamp(least, 4.0) as u8
    }
}

/// A character with so many dots, 0 to 4, in its left and its right half.
fn symbol(symbols: Symbols, down: bool, left: u8, right: u8) -> char {
    let (l, r) = (usize::from(left.min(4)), usize::from(right.min(4)));
    match symbols {
        Symbols::Braille => {
            // From the bottom to the top.
            const LEFT: [u32; 4] = [0x40, 0x04, 0x02, 0x01];
            const RIGHT: [u32; 4] = [0x80, 0x20, 0x10, 0x08];
            let set = |dots: [u32; 4], n: usize| -> u32 {
                if down {
                    dots[4 - n..].iter().sum()
                } else {
                    dots[..n].iter().sum()
                }
            };
            match set(LEFT, l) + set(RIGHT, r) {
                0 => ' ',
                dots => char::from_u32(0x2800 + dots).unwrap_or(' '),
            }
        }
        Symbols::Block => {
            const UP: [[char; 3]; 3] = [[' ', '▗', '▐'], ['▖', '▄', '▟'], ['▌', '▙', '█']];
            const DOWN: [[char; 3]; 3] = [[' ', '▝', '▐'], ['▘', '▀', '▜'], ['▌', '▛', '█']];
            let blocks = if down { DOWN } else { UP };
            blocks[l.div_ceil(2)][r.div_ceil(2)]
        }
        Symbols::Shade => {
            const SHADES: [&str; 5] = [" ░░▒▒", "░░▒▒█", "░▒▒▒█", "▒▒▒██", "▒████"];
            SHADES[l].chars().nth(r).unwrap_or(' ')
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn lines(b: &Buffer) -> Vec<String> {
        let rows = b.content.chunks(usize::from(b.area.width.max(1)));
        rows.map(|r| r.iter().map(|c| c.symbol()).collect())
            .collect()
    }

    fn canvas(w: u16, h: u16, paint: impl FnOnce(&mut Canvas)) -> Buffer {
        let mut to = Buffer::empty(Rect::new(0, 0, w, h));
        paint(&mut Canvas::new(&mut to, &Look::default()));
        to
    }

    fn past(values: &[f64]) -> Past {
        let mut p = Past::new(64);
        values.iter().for_each(|v| p.push(*v));
        p
    }

    #[test]
    fn a_box_has_its_titles_in_its_lines() {
        let b = canvas(16, 3, |c| {
            let titles = Titles {
                top: "proc",
                bottom: "end",
                number: Some(4),
            };
            c.frame(c.to.area, Color::Red, titles);
        });
        assert_eq!(
            lines(&b),
            ["╭─┐⁴proc┌──────╮", "│              │", "╰─┘⁴end└───────╯"]
        );
    }

    #[test]
    fn a_graph_is_two_values_to_a_character_and_ends_with_the_last() {
        let draw = |values: &[f64], w, h, down, floor| {
            let b = canvas(w, h, |c| {
                let g = Graph {
                    down,
                    floor,
                    ..Graph::new(Symbols::Braille, Colors::One(Color::Red))
                };
                c.graph(c.to.area, &past(values), g);
            });
            lines(&b)
        };
        assert_eq!(
            draw(&[0.0, 25.0, 50.0, 75.0, 100.0, 0.0], 4, 1, false, false),
            [" ⢀⣴⡇"]
        );
        assert_eq!(draw(&[100.0], 2, 1, false, false), [" ⢸"]);
        assert_eq!(draw(&[], 3, 1, false, true), ["   "]);
        assert_eq!(draw(&[50.0, 100.0], 1, 2, false, false), ["⢸", "⣿"]);
        assert_eq!(draw(&[50.0, 100.0], 1, 2, true, false), ["⣿", "⢸"]);
        assert_eq!(draw(&[0.0, 0.0], 1, 2, false, true), [" ", "⣀"]);
        assert_eq!(draw(&[0.0, 0.0], 1, 2, true, true), ["⠉", " "]);
        // More than fits: the newest are the ones that stay.
        let many: Vec<f64> = (0..50).map(|n| if n < 46 { 0.0 } else { 100.0 }).collect();
        assert_eq!(draw(&many, 4, 1, false, false), ["  ⣿⣿"]);
    }

    /// As in the tables of btop, a row for each number of dots on the left.
    #[test]
    fn symbols_are_those_of_btop() {
        let all = |symbols, down| -> Vec<String> {
            let row = |l| (0..5).map(|r| symbol(symbols, down, l, r)).collect();
            (0..5).map(row).collect()
        };
        assert_eq!(
            all(Symbols::Braille, false),
            [" ⢀⢠⢰⢸", "⡀⣀⣠⣰⣸", "⡄⣄⣤⣴⣼", "⡆⣆⣦⣶⣾", "⡇⣇⣧⣷⣿"]
        );
        assert_eq!(
            all(Symbols::Braille, true),
            [" ⠈⠘⠸⢸", "⠁⠉⠙⠹⢹", "⠃⠋⠛⠻⢻", "⠇⠏⠟⠿⢿", "⡇⡏⡟⡿⣿"]
        );
        assert_eq!(
            all(Symbols::Block, false),
            [" ▗▗▐▐", "▖▄▄▟▟", "▖▄▄▟▟", "▌▙▙██", "▌▙▙██"]
        );
        assert_eq!(
            all(Symbols::Block, true),
            [" ▝▝▐▐", "▘▀▀▜▜", "▘▀▀▜▜", "▌▛▛██", "▌▛▛██"]
        );
        assert_eq!(all(Symbols::Shade, true)[2], "░▒▒▒█");
    }

    #[test]
    fn a_meter_is_as_long_as_its_percentage() {
        let (on, off) = (Theme::default().cpu, Color::Black);
        for (percent, length) in [
            (0.0, 0),
            (9.0, 0),
            (10.0, 1),
            (55.0, 5),
            (100.0, 10),
            (1e9, 10),
        ] {
            let b = canvas(12, 1, |c| {
                c.pen(0, 0).meter(percent, 10, &on, off);
            });
            let lit = b
                .content
                .iter()
                .filter(|c| c.symbol() == "■" && c.fg != off);
            assert_eq!(lit.count(), length, "{percent}");
            assert_eq!(lines(&b), ["■■■■■■■■■■  "]);
        }
    }

    #[test]
    fn text_keeps_to_its_columns() {
        let b = canvas(20, 1, |c| {
            let mut p = c.pen(0, 0);
            p.left("日本語", 5).text("|").right("abc", 2).text("|");
            p.center("x", 4).text("|").right("é", 3).text("|");
        });
        assert_eq!(lines(&b), ["日 本  |ab|  x |  é|  "]);
        // Past the edges there is nothing to write on.
        canvas(4, 1, |c| {
            c.pen(2, 0).text("abcdef").repeat("─", 9).text("日本");
            c.pen(0, 7).text("abc").text("日").repeat("x", 3);
        });
    }
}
