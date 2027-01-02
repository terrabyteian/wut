//! How the monitor looks, as set up for btop. Its settings are read and never written:
//! whoever has btop the way they like it gets the same here, and keys that change
//! something do so until wut ends.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::theme::{Depth, Theme};

/// Where packages put themes.
const SHARED: [&str; 3] = [
    "/usr/share/btop/themes",
    "/usr/local/share/btop/themes",
    "/opt/homebrew/share/btop/themes",
];
/// Without settings of btop's.
const INTERVAL: u64 = 1000;

/// The characters that graphs are made of.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Symbols {
    Braille,
    Block,
    Shade,
}

impl Symbols {
    fn named(name: &str) -> Option<Self> {
        match name {
            "braille" => Some(Symbols::Braille),
            "block" => Some(Symbols::Block),
            "tty" => Some(Symbols::Shade),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Panel {
    Cpu,
    Memory,
    Network,
    Processes,
    /// A graphics card, by number.
    Card(u8),
}

impl Panel {
    fn named(name: &str) -> Option<Self> {
        match name {
            "cpu" => Some(Panel::Cpu),
            "mem" => Some(Panel::Memory),
            "net" => Some(Panel::Network),
            "proc" => Some(Panel::Processes),
            _ => match name.strip_prefix("gpu")?.parse() {
                Ok(n @ 0..=5) => Some(Panel::Card(n)),
                _ => None,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum By {
    Pid,
    Name,
    Command,
    Threads,
    User,
    Memory,
    Cpu,
    /// The CPU time it has used for as long as it has been there, with whatever is busy
    /// right now on top.
    CpuLazy,
}

impl By {
    pub const ALL: [(By, &'static str); 8] = [
        (By::Pid, "pid"),
        (By::Name, "program"),
        (By::Command, "arguments"),
        (By::Threads, "threads"),
        (By::User, "user"),
        (By::Memory, "memory"),
        (By::Cpu, "cpu direct"),
        (By::CpuLazy, "cpu lazy"),
    ];

    pub fn name(self) -> &'static str {
        By::ALL
            .iter()
            .find(|(by, _)| *by == self)
            .map_or("", |b| b.1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Scale {
    Celsius,
    Fahrenheit,
    Kelvin,
    Rankine,
}

/// One view out of several to cycle through.
#[derive(Clone, PartialEq, Debug)]
pub struct Preset {
    panels: Vec<(Panel, bool, Option<Symbols>)>,
}

/// Names are those of btop's settings where there is no better one.
#[derive(Clone, PartialEq, Debug)]
pub struct Settings {
    pub interval_ms: u64,
    pub vim_keys: bool,
    pub mouse: bool,
    pub rounded: bool,
    pub panels: Vec<Panel>,
    pub presets: Vec<Preset>,

    pub cpu_symbols: Symbols,
    pub memory_symbols: Symbols,
    pub network_symbols: Symbols,
    pub process_symbols: Symbols,
    pub card_symbols: Symbols,

    pub cpu_at_bottom: bool,
    pub cpu_inverts_lower: bool,
    pub cpu_single_graph: bool,
    pub cpu_name: String,
    pub shows_clock: bool,
    pub shows_uptime: bool,
    pub shows_watts: bool,
    pub shows_temperatures: bool,
    pub shows_core_temperatures: bool,
    pub scale: Scale,
    pub time_format: String,
    /// Whether the processor's panel has a line for each card: always, never, or if the
    /// card has no panel of its own.
    pub cards_with_cpu: Option<bool>,
    pub card_mirrors_graph: bool,

    pub memory_graphs: bool,
    pub memory_below_network: bool,
    pub shows_swap: bool,
    pub swap_is_disk: bool,
    pub shows_disks: bool,
    pub only_listed: bool,
    pub disks: Vec<String>,
    /// Those are the ones to leave out.
    pub disks_excluded: bool,
    pub shows_io: bool,
    pub io_graphs: bool,
    pub io_graphs_combined: bool,

    pub upload_on_top: bool,
    /// What the graphs reach up to if they do not adapt, in bytes per second.
    pub download_scale: f64,
    pub upload_scale: f64,
    pub scale_adapts: bool,
    pub scale_shared: bool,
    pub interface: String,

    pub sort: By,
    pub reversed: bool,
    pub tree: bool,
    pub process_colors: bool,
    pub process_gradient: bool,
    /// 100% is one core, and not the whole machine.
    pub per_core: bool,
    pub memory_in_bytes: bool,
    pub process_graphs: bool,
    pub processes_left: bool,
    pub hides_kernel: bool,
    pub follows_detailed: bool,

    pub decimal_sizes: bool,
    pub decimal_bits: bool,
}

/// What the file says, before it is known to mean anything.
struct Said<'a>(Vec<(&'a str, &'a str)>);

impl<'a> Said<'a> {
    fn parse(text: &'a str) -> Self {
        let lines = text.lines().filter(|l| !l.trim_start().starts_with('#'));
        let pairs = lines.filter_map(|l| l.split_once('='));
        Said(
            pairs
                .map(|(k, v)| (k.trim(), v.trim().trim_matches('"')))
                .collect(),
        )
    }
    fn text(&self, name: &str) -> Option<&'a str> {
        let found = self.0.iter().rev().find(|(k, _)| *k == name);
        found.map(|(_, v)| *v)
    }
    fn is(&self, name: &str, otherwise: bool) -> bool {
        match self.text(name).map(str::to_ascii_lowercase).as_deref() {
            Some("true") => true,
            Some("false") => false,
            _ => otherwise,
        }
    }
    fn number(&self, name: &str) -> Option<u64> {
        self.text(name)?.parse().ok()
    }
}

impl Settings {
    pub fn parse(text: &str) -> Self {
        let said = Said::parse(text);
        let all = Symbols::named(said.text("graph_symbol").unwrap_or(""));
        let all = all.unwrap_or(Symbols::Braille);
        let symbols = |name| said.text(name).and_then(Symbols::named).unwrap_or(all);
        let panels = said.text("shown_boxes").unwrap_or("cpu mem net proc");
        let mut panels: Vec<Panel> = panels.split(' ').filter_map(Panel::named).collect();
        panels.dedup();
        let words = |name| {
            let text = said.text(name).unwrap_or("");
            text.split_whitespace().map(str::to_string)
        };
        let mut disks: Vec<String> = words("disks_filter").collect();
        let mut disks_excluded = false;
        if let Some(first) = disks.first_mut() {
            if let Some(rest) = first.strip_prefix("exclude=") {
                (*first, disks_excluded) = (rest.to_string(), true);
            }
        }
        // In megabits.
        let scale = |name| said.number(name).unwrap_or(100) as f64 * 1024.0 * 1024.0 / 8.0;
        let sort = said.text("proc_sorting");
        let sort = By::ALL.iter().find(|(_, name)| Some(*name) == sort);
        let decimal_sizes = said.is("base_10_sizes", false);
        let mut presets = vec![Preset::standard()];
        if said.text("disable_presets") != Some("Custom") {
            presets.extend(words("presets").filter_map(|p| Preset::parse(&p)).take(9));
        }
        Settings {
            interval_ms: said
                .number("update_ms")
                .map_or(INTERVAL, |ms| ms.clamp(100, 86_400_000)),
            vim_keys: said.is("vim_keys", false),
            mouse: !said.is("disable_mouse", false),
            rounded: said.is("rounded_corners", true),
            panels,
            presets,
            cpu_symbols: symbols("graph_symbol_cpu"),
            memory_symbols: symbols("graph_symbol_mem"),
            network_symbols: symbols("graph_symbol_net"),
            process_symbols: symbols("graph_symbol_proc"),
            card_symbols: symbols("graph_symbol_gpu"),
            cpu_at_bottom: said.is("cpu_bottom", false),
            cpu_inverts_lower: said.is("cpu_invert_lower", true),
            cpu_single_graph: said.is("cpu_single_graph", false),
            cpu_name: said.text("custom_cpu_name").unwrap_or("").into(),
            shows_clock: said.is("show_cpu_freq", true),
            shows_uptime: said.is("show_uptime", true),
            shows_watts: said.is("show_cpu_watts", true),
            shows_temperatures: said.is("check_temp", true),
            shows_core_temperatures: said.is("show_coretemp", true),
            scale: match said.text("temp_scale") {
                Some("fahrenheit") => Scale::Fahrenheit,
                Some("kelvin") => Scale::Kelvin,
                Some("rankine") => Scale::Rankine,
                _ => Scale::Celsius,
            },
            time_format: said.text("clock_format").unwrap_or("%X").into(),
            cards_with_cpu: match said.text("show_gpu_info") {
                Some("On") => Some(true),
                Some("Off") => Some(false),
                _ => None,
            },
            card_mirrors_graph: said.is("gpu_mirror_graph", true),
            memory_graphs: said.is("mem_graphs", true),
            memory_below_network: said.is("mem_below_net", false),
            shows_swap: said.is("show_swap", true),
            swap_is_disk: said.is("swap_disk", true),
            shows_disks: said.is("show_disks", true),
            only_listed: said.is("use_fstab", true),
            disks,
            disks_excluded,
            shows_io: said.is("show_io_stat", true),
            io_graphs: said.is("io_mode", false),
            io_graphs_combined: said.is("io_graph_combined", false),
            upload_on_top: said.is("swap_upload_download", false),
            download_scale: scale("net_download"),
            upload_scale: scale("net_upload"),
            scale_adapts: said.is("net_auto", true),
            scale_shared: said.is("net_sync", true),
            interface: said.text("net_iface").unwrap_or("").into(),
            sort: sort.map_or(By::CpuLazy, |(by, _)| *by),
            reversed: said.is("proc_reversed", false),
            tree: said.is("proc_tree", false),
            process_colors: said.is("proc_colors", true),
            process_gradient: said.is("proc_gradient", true),
            per_core: said.is("proc_per_core", false),
            memory_in_bytes: said.is("proc_mem_bytes", true),
            process_graphs: said.is("proc_cpu_graphs", true),
            processes_left: said.is("proc_left", false),
            hides_kernel: said.is("proc_filter_kernel", false),
            follows_detailed: said.is("proc_follow_detailed", true),
            decimal_sizes,
            decimal_bits: match said.text("base_10_bitrate") {
                Some("True") => true,
                Some("False") => false,
                _ => decimal_sizes,
            },
        }
    }

    pub fn has(&self, panel: Panel) -> bool {
        self.panels.contains(&panel)
    }

    pub fn cards_shown(&self) -> usize {
        let is_card = |p: &&Panel| matches!(p, Panel::Card(_));
        self.panels.iter().filter(is_card).count()
    }

    pub fn apply(&mut self, preset: &Preset) {
        self.panels = preset.panels.iter().map(|(p, ..)| *p).collect();
        for (panel, moved, symbols) in &preset.panels {
            let own = match panel {
                Panel::Cpu => {
                    self.cpu_at_bottom = *moved;
                    &mut self.cpu_symbols
                }
                Panel::Memory => {
                    self.memory_below_network = *moved;
                    &mut self.memory_symbols
                }
                Panel::Processes => {
                    self.processes_left = *moved;
                    &mut self.process_symbols
                }
                Panel::Network => &mut self.network_symbols,
                Panel::Card(_) => &mut self.card_symbols,
            };
            *own = symbols.unwrap_or(Symbols::Braille);
        }
    }
}

impl Preset {
    /// The one that is there without any settings.
    fn standard() -> Self {
        let all = [Panel::Cpu, Panel::Memory, Panel::Network, Panel::Processes];
        Preset {
            panels: all.map(|p| (p, false, None)).to_vec(),
        }
    }

    /// `cpu:1:default,proc:0:braille`: each panel, whether it is in its other place, and
    /// what its graphs are made of.
    fn parse(text: &str) -> Option<Self> {
        let one = |part: &str| {
            let mut f = part.split(':');
            let (panel, moved, symbols) = (f.next()?, f.next()?, f.next()?);
            let known = symbols == "default" || Symbols::named(symbols).is_some();
            (known && f.next().is_none()).then_some((
                Panel::named(panel)?,
                moved == "1",
                Symbols::named(symbols),
            ))
        };
        let panels = text.split(',').map(one).collect::<Option<Vec<_>>>()?;
        Some(Preset { panels })
    }
}

/// Settings and colors, and the files they are from.
pub struct Look {
    pub settings: Settings,
    pub theme: Theme,
    theme_file: Option<PathBuf>,
    theme_changed: Option<SystemTime>,
    background: bool,
    depth: Depth,
}

impl Look {
    pub fn read() -> Self {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or(home.map(|h| h.join(".config")));
        let own = config.map(|c| c.join("btop"));
        let text = own.as_ref().and_then(|d| text_of(&d.join("btop.conf")));
        let colors = std::env::var("COLORTERM").unwrap_or_default();
        let all_colors = ["truecolor", "24bit"].contains(&colors.as_str());
        let mut dirs: Vec<PathBuf> = own.iter().map(|d| d.join("themes")).collect();
        dirs.extend(SHARED.map(PathBuf::from));
        Look::from(text.as_deref().unwrap_or(""), &dirs, all_colors)
    }

    /// Without any files.
    pub fn plain() -> Self {
        Look::from("", &[], true)
    }

    /// `all_colors`: whether the terminal is known to have them, in case nobody says.
    fn from(text: &str, themes: &[PathBuf], all_colors: bool) -> Self {
        let said = Said::parse(text);
        let depth = if said.is("truecolor", all_colors) && !said.is("lowcolor", false) {
            Depth::All
        } else {
            Depth::Indexed
        };
        let mut look = Look {
            settings: Settings::parse(text),
            theme: Theme::default(),
            theme_file: said.text("color_theme").and_then(|t| find(t, themes)),
            theme_changed: None,
            background: said.is("theme_background", true),
            depth,
        };
        look.load();
        look
    }

    fn load(&mut self) {
        let file = self.theme_file.as_deref();
        self.theme_changed = file.and_then(changed);
        let text = file.and_then(text_of).unwrap_or_default();
        self.theme = Theme::parse(&text, self.background, self.depth);
    }

    /// Takes on a theme that has been switched since, and says whether it did. What
    /// `current.theme` links to changes with the desktop's.
    pub fn follow_theme(&mut self) -> bool {
        let now = self.theme_file.as_deref().and_then(changed);
        let new = now.is_some() && now != self.theme_changed;
        if new {
            self.load();
        }
        new
    }
}

/// Settings are a few KB. Whatever is larger is something else.
fn text_of(path: &Path) -> Option<String> {
    let size = std::fs::metadata(path).ok().filter(|m| m.is_file())?.len();
    (size < 1 << 20)
        .then(|| std::fs::read(path).ok())?
        .map(|b| String::from_utf8_lossy(&b).into_owned())
}

fn changed(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// A theme goes by the name of its file, or by all of its path.
fn find(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    if name.contains('/') {
        return Some(name.into()).filter(|p: &PathBuf| p.is_file());
    }
    let mut files = dirs.iter().map(|d| d.join(format!("{name}.theme")));
    files.find(|f| f.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn without_a_file_it_is_what_btop_starts_with() {
        let s = Settings::parse("");
        assert_eq!(
            s.panels,
            [Panel::Cpu, Panel::Memory, Panel::Network, Panel::Processes]
        );
        assert_eq!((s.sort, s.interval_ms), (By::CpuLazy, INTERVAL));
        assert!(s.rounded && s.shows_disks && !s.vim_keys && !s.per_core);
        assert_eq!(s.cards_with_cpu, None);
    }

    #[test]
    fn what_the_file_says_goes() {
        let s = Settings::parse(
            "#? Config file for btop v. 1.4.8\n\
             # vim_keys = false\n\
             vim_keys = true\n\
             update_ms = 500\n\
             shown_boxes = \"proc gpu0 gpu9 sofa\"\n\
             proc_sorting = \"memory\"\n\
             graph_symbol = \"block\"\n\
             graph_symbol_net = \"tty\"\n\
             disks_filter = \"exclude=/boot /efi\"\n\
             base_10_sizes = True\n\
             net_download = 8\n",
        );
        assert!(s.vim_keys && s.decimal_sizes && s.decimal_bits);
        assert_eq!(s.interval_ms, 500);
        assert_eq!(s.panels, [Panel::Processes, Panel::Card(0)]);
        assert_eq!(s.cards_shown(), 1);
        assert_eq!(s.sort, By::Memory);
        assert_eq!(s.cpu_symbols, Symbols::Block);
        assert_eq!(s.network_symbols, Symbols::Shade);
        assert!(s.disks_excluded);
        assert_eq!(s.disks, ["/boot", "/efi"]);
        assert_eq!(s.download_scale, 1024.0 * 1024.0);
    }

    #[test]
    fn nonsense_is_as_good_as_nothing() {
        let plain = Settings::parse("");
        for text in ["update_ms = soon", "vim_keys = perhaps", "= = =", "\0\n\""] {
            assert_eq!(Settings::parse(text), plain, "{text:?}");
        }
        assert_eq!(Settings::parse("update_ms = 0").interval_ms, 100);
    }

    #[test]
    fn presets_put_panels_in_their_other_place() {
        let mut s = Settings::parse(
            "presets = \"cpu:1:default,proc:0:default mem:0:block bad:0:default cpu:0\"",
        );
        assert_eq!(s.presets.len(), 3);
        let second = s.presets[1].clone();
        s.apply(&second);
        assert_eq!(s.panels, [Panel::Cpu, Panel::Processes]);
        assert!(s.cpu_at_bottom);
        let third = s.presets[2].clone();
        s.apply(&third);
        assert_eq!(s.memory_symbols, Symbols::Block);
    }

    #[test]
    fn a_theme_that_is_switched_is_taken_on() {
        let dir = std::env::temp_dir().join(format!("wut-look-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("current.theme");
        std::fs::write(&file, "theme[title]=\"#102030\"").unwrap();
        let mut look = Look::from(
            "color_theme = \"current\"",
            std::slice::from_ref(&dir),
            true,
        );
        let title = |l: &Look| l.theme.title;
        assert_eq!(title(&look), ratatui::style::Color::Rgb(16, 32, 48));
        assert!(!look.follow_theme());

        std::fs::write(&file, "theme[title]=\"#ff0000\"").unwrap();
        let later = SystemTime::now() + std::time::Duration::from_secs(5);
        let open = std::fs::File::options().write(true).open(&file).unwrap();
        open.set_modified(later).unwrap();
        assert!(look.follow_theme());
        assert_eq!(title(&look), ratatui::style::Color::Rgb(255, 0, 0));

        // For a moment there is none, while the desktop switches. The old one will do.
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!look.follow_theme());
        assert_eq!(title(&look), ratatui::style::Color::Rgb(255, 0, 0));
    }
}
