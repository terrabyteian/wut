//! Colors, from the theme files that btop uses. The ones here are its default.

use ratatui::style::Color;

/// Colors for 0 to 100%.
pub type Gradient = [Color; 101];

/// What the terminal can show.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Depth {
    All,
    /// The 256 that nearly every terminal has.
    Indexed,
}

pub struct Theme {
    pub background: Color,
    pub text: Color,
    pub title: Color,
    /// Keys, and whatever else should stand out.
    pub key: Color,
    pub selected_bg: Color,
    pub selected_fg: Color,
    pub inactive: Color,
    pub graph_text: Color,
    pub meter_bg: Color,
    /// The state of a process that runs, and the graph of its memory.
    pub misc: Color,
    pub cpu_box: Color,
    pub memory_box: Color,
    pub network_box: Color,
    pub process_box: Color,
    pub line: Color,
    pub paused_bg: Color,
    pub following_bg: Color,
    pub banner_bg: Color,
    pub banner_fg: Color,
    pub followed_bg: Color,
    pub followed_fg: Color,

    pub temperature: Gradient,
    pub cpu: Gradient,
    pub free: Gradient,
    pub cached: Gradient,
    pub available: Gradient,
    pub used: Gradient,
    pub download: Gradient,
    pub upload: Gradient,
    pub process: Gradient,
    /// From a row that is selected to the ones far from it, and then the same for
    /// figures that are not worth a color of their own.
    pub near: Gradient,
    pub near_color: Gradient,
}

type Rgb = [u8; 3];

/// The name of each color in a theme file, and what it is if the file does not say.
const DEFAULT: [(&str, Rgb); 49] = [
    ("main_bg", gray(0x00)),
    ("main_fg", gray(0xcc)),
    ("title", gray(0xee)),
    ("hi_fg", hex(0xb54040)),
    ("selected_bg", hex(0x6a2f2f)),
    ("selected_fg", gray(0xee)),
    ("inactive_fg", gray(0x40)),
    ("graph_text", gray(0x60)),
    ("meter_bg", gray(0x40)),
    ("proc_misc", hex(0x0de756)),
    ("cpu_box", hex(0x556d59)),
    ("mem_box", hex(0x6c6c4b)),
    ("net_box", hex(0x5c588d)),
    ("proc_box", hex(0x805252)),
    ("div_line", gray(0x30)),
    ("temp_start", hex(0x4897d4)),
    ("temp_mid", hex(0x5474e8)),
    ("temp_end", hex(0xff40b6)),
    ("cpu_start", hex(0x77ca9b)),
    ("cpu_mid", hex(0xcbc06c)),
    ("cpu_end", hex(0xdc4c4c)),
    ("free_start", hex(0x384f21)),
    ("free_mid", hex(0xb5e685)),
    ("free_end", hex(0xdcff85)),
    ("cached_start", hex(0x163350)),
    ("cached_mid", hex(0x74e6fc)),
    ("cached_end", hex(0x26c5ff)),
    ("available_start", hex(0x4e3f0e)),
    ("available_mid", hex(0xffd77a)),
    ("available_end", hex(0xffb814)),
    ("used_start", hex(0x592b26)),
    ("used_mid", hex(0xd9626d)),
    ("used_end", hex(0xff4769)),
    ("download_start", hex(0x291f75)),
    ("download_mid", hex(0x4f43a3)),
    ("download_end", hex(0xb0a9de)),
    ("upload_start", hex(0x620665)),
    ("upload_mid", hex(0x7d4180)),
    ("upload_end", hex(0xdcafde)),
    ("process_start", hex(0x80d0a3)),
    ("process_mid", hex(0xdcd179)),
    ("process_end", hex(0xd45454)),
    ("proc_pause_bg", hex(0xb54040)),
    ("proc_follow_bg", hex(0x4040b5)),
    ("proc_banner_bg", hex(0x7b407b)),
    ("proc_banner_fg", gray(0xee)),
    ("followed_bg", hex(0x4040b5)),
    ("followed_fg", gray(0xee)),
    ("", gray(0)),
];

const fn gray(n: u8) -> Rgb {
    [n, n, n]
}

const fn hex(n: u32) -> Rgb {
    [(n >> 16) as u8, (n >> 8) as u8, n as u8]
}

/// `#rrggbb`, `#gg` for a gray, or three decimal numbers.
fn rgb(text: &str) -> Option<Rgb> {
    if let Some(digits) = text.strip_prefix('#') {
        let n = u32::from_str_radix(digits, 16).ok()?;
        return match digits.len() {
            2 => Some(gray(n as u8)),
            6 => Some(hex(n)),
            _ => None,
        };
    }
    let mut n = text.split_whitespace().map(|n| n.parse().ok());
    let color = [n.next()??, n.next()??, n.next()??];
    n.next().is_none().then_some(color)
}

/// `theme[main_bg]="#00"`, one to a line.
fn entries(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let lines = text.lines().filter(|l| !l.starts_with('#'));
    lines.filter_map(|l| {
        let (name, value) = l.split_once('[')?.1.split_once(']')?;
        let value = value.split_once('=')?.1.trim();
        let value = match value.strip_prefix('"') {
            Some(quoted) => quoted.split('"').next()?,
            None => value,
        };
        Some((name, value))
    })
}

fn shown([r, g, b]: Rgb, depth: Depth) -> Color {
    if depth == Depth::All {
        return Color::Rgb(r, g, b);
    }
    let round = |n: u8, step: u8| (f32::from(n) / f32::from(step)).round() as u8;
    // There are more grays than any other color.
    let grays = [round(r, 11), round(g, 11), round(b, 11)];
    if grays[0] == grays[1] && grays[1] == grays[2] {
        return Color::Indexed(232 + grays[0]);
    }
    Color::Indexed(16 + 36 * round(r, 51) + 6 * round(g, 51) + round(b, 51))
}

/// From one color to the next, by way of a third one if there is that. Without an end
/// it is the same all the way.
fn gradient(start: Rgb, mid: Option<Rgb>, end: Option<Rgb>, depth: Depth) -> Gradient {
    let Some(end) = end else {
        return [shown(start, depth); 101];
    };
    let between = |a: Rgb, b: Rgb, at: i32, of: i32| {
        let mix = |i: usize| {
            let (a, b) = (i32::from(a[i]), i32::from(b[i]));
            (a + at * (b - a) / of) as u8
        };
        [mix(0), mix(1), mix(2)]
    };
    std::array::from_fn(|i| {
        let i = i as i32;
        let color = match mid {
            Some(mid) if i <= 50 => between(start, mid, i, 50),
            Some(mid) => between(mid, end, i - 50, 50),
            None => between(start, end, i, 100),
        };
        shown(color, depth)
    })
}

impl Theme {
    /// `background`: whether the theme's own is to be used, or that of the terminal.
    pub fn parse(text: &str, background: bool, depth: Depth) -> Self {
        let said: Vec<(&str, &str)> = entries(text).collect();
        let value = |name: &str| said.iter().rev().find(|(n, _)| *n == name).map(|e| e.1);
        let default = |name: &str| DEFAULT.iter().find(|(n, _)| *n == name).map(|d| d.1);
        let own = |name: &str| value(name).and_then(rgb);
        let color = |name: &str| own(name).or(default(name)).unwrap_or_default();
        let or = |name: &str, other: &str| own(name).unwrap_or_else(|| color(other));
        let one = |name: &str| shown(color(name), depth);
        // Empty means that there is none.
        let point = |name: String| match value(&name) {
            Some("") => None,
            _ => Some(color(&name)),
        };
        let whole = |name: &str| {
            let (mid, end) = (format!("{name}_mid"), format!("{name}_end"));
            gradient(
                color(&format!("{name}_start")),
                point(mid),
                point(end),
                depth,
            )
        };
        // A file without those for processes means those of the processor. An empty one
        // has nothing to say, and then it is all the default.
        let theirs = if said.is_empty() || own("process_start").is_some() {
            "process"
        } else {
            "cpu"
        };
        let has_graph_text = said.is_empty() || own("graph_text").is_some();
        let has_meter = said.is_empty() || own("meter_bg").is_some();
        let (text, inactive) = (color("main_fg"), color("inactive_fg"));
        let bare = !background || value("main_bg") == Some("");
        Theme {
            background: if bare { Color::Reset } else { one("main_bg") },
            text: one("main_fg"),
            title: one("title"),
            key: one("hi_fg"),
            selected_bg: one("selected_bg"),
            selected_fg: one("selected_fg"),
            inactive: one("inactive_fg"),
            graph_text: one(if has_graph_text {
                "graph_text"
            } else {
                "inactive_fg"
            }),
            meter_bg: one(if has_meter { "meter_bg" } else { "inactive_fg" }),
            misc: one("proc_misc"),
            cpu_box: one("cpu_box"),
            memory_box: one("mem_box"),
            network_box: one("net_box"),
            process_box: one("proc_box"),
            line: one("div_line"),
            paused_bg: one("proc_pause_bg"),
            following_bg: one("proc_follow_bg"),
            banner_bg: one("proc_banner_bg"),
            banner_fg: one("proc_banner_fg"),
            followed_bg: one("followed_bg"),
            followed_fg: one("followed_fg"),
            temperature: whole("temp"),
            cpu: whole("cpu"),
            free: whole("free"),
            cached: whole("cached"),
            available: whole("available"),
            used: whole("used"),
            download: whole("download"),
            upload: whole("upload"),
            process: whole(theirs),
            near: gradient(text, None, Some(inactive), depth),
            near_color: gradient(
                inactive,
                None,
                Some(or(
                    "process_start",
                    if said.is_empty() {
                        "process_start"
                    } else {
                        "cpu_start"
                    },
                )),
                depth,
            ),
        }
    }
}

impl Default for Theme {
    fn default() -> Self {
        Theme::parse("", true, Depth::All)
    }
}

/// The color for a percentage.
pub fn at(gradient: &Gradient, percent: f64) -> Color {
    gradient[percent.clamp(0.0, 100.0) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_are_written_in_three_ways() {
        assert_eq!(rgb("#102030"), Some([16, 32, 48]));
        assert_eq!(rgb("#cc"), Some([204; 3]));
        assert_eq!(rgb("1 2 255"), Some([1, 2, 255]));
        for bad in ["", "#", "#12345", "#xyzxyz", "1 2", "1 2 3 4", "1 2 256"] {
            assert_eq!(rgb(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_gradient_passes_through_its_middle() {
        let t = Theme::parse(
            "# comment\n\
             theme[cpu_start]=\"#000000\"\n\
             theme[cpu_mid]=\"#646464\"\n\
             theme[cpu_end]=\"#ff0000\"\n\
             theme[used_start]=\"#0a0000\"\n\
             theme[used_mid]=\"\"\n\
             theme[used_end]=\"#6e0000\"\n\
             theme[free_start]='#111111'\n\
             theme[cached_start]=\"#222222\"\n\
             theme[cached_end]=\"\"\n",
            true,
            Depth::All,
        );
        let red = |c: Color| match c {
            Color::Rgb(r, ..) => r,
            c => panic!("{c:?}"),
        };
        assert_eq!([0, 25, 50, 100].map(|i| red(t.cpu[i])), [0, 50, 100, 255]);
        assert_eq!([0, 50, 100].map(|i| red(t.used[i])), [10, 60, 110]);
        assert_eq!(
            t.cached[0], t.cached[100],
            "without an end it does not change"
        );
        assert_eq!(t.free[0], Color::Rgb(0x38, 0x4f, 0x21), "not a color");
        assert_eq!(
            t.process, t.cpu,
            "what a theme leaves out is like the processor's"
        );
        assert_eq!(t.graph_text, t.inactive);
    }

    #[test]
    fn the_background_can_be_the_terminals() {
        let bg = |text, own| Theme::parse(text, own, Depth::All).background;
        assert_eq!(bg("", true), Color::Rgb(0, 0, 0));
        assert_eq!(bg("", false), Color::Reset);
        assert_eq!(bg("theme[main_bg]=\"\"", true), Color::Reset);
        assert_eq!(bg("theme[main_bg]=\"#010203\"", true), Color::Rgb(1, 2, 3));
    }

    #[test]
    fn few_colors_are_close_to_the_many() {
        assert_eq!(shown([255, 0, 0], Depth::Indexed), Color::Indexed(196));
        assert_eq!(shown([0, 0, 0], Depth::Indexed), Color::Indexed(232));
        assert_eq!(shown([255; 3], Depth::Indexed), Color::Indexed(255));
    }

    #[test]
    fn a_percentage_out_of_range_has_a_color_too() {
        let t = Theme::default();
        assert_eq!(at(&t.cpu, -3.0), t.cpu[0]);
        assert_eq!(at(&t.cpu, 1e9), t.cpu[100]);
        assert_eq!(at(&t.cpu, f64::NAN), t.cpu[0]);
    }
}
