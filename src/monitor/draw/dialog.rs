//! What is open over the panels: the menu, help, and questions about a process.

use ratatui::layout::Rect;
use ratatui::style::Color;

use super::{cut, Canvas, Titles, BELOW};
use crate::monitor::dialog::{Answer, Dialog, Entry, Open, COLUMNS};
use crate::monitor::{Command, Monitor};
use crate::screen::columns;
use crate::sys::{self, ProcKey};
use crate::theme::at;

const BANNER: [&str; 6] = [
    "██╗    ██╗██╗   ██╗████████╗",
    "██║    ██║██║   ██║╚══██╔══╝",
    "██║ █╗ ██║██║   ██║   ██║   ",
    "██║███╗██║██║   ██║   ██║   ",
    "╚███╔███╔╝╚██████╔╝   ██║   ",
    " ╚══╝╚══╝  ╚═════╝    ╚═╝   ",
];

fn lettering(entry: Entry) -> [&'static str; 3] {
    match entry {
        Entry::Apps => ["┌─┐┌─┐┌─┐┌─┐", "├─┤├─┘├─┘└─┐", "┴ ┴┴  ┴  └─┘"],
        Entry::Heat => ["┬ ┬┌─┐┌─┐┌┬┐", "├─┤├┤ ├─┤ │ ", "┴ ┴└─┘┴ ┴ ┴ "],
        Entry::Help => ["┬ ┬┌─┐┬  ┌─┐", "├─┤├┤ │  ├─┘", "┴ ┴└─┘┴─┘┴  "],
        Entry::Quit => ["┌─┐ ┬ ┬┬┌┬┐", "│─┼┐│ ││ │ ", "└─┘└└─┘┴ ┴ "],
    }
}

/// The same in double lines.
fn doubled(line: &str) -> String {
    const PAIRS: [(char, char); 11] = [
        ('─', '═'),
        ('│', '║'),
        ('┌', '╔'),
        ('┐', '╗'),
        ('└', '╚'),
        ('┘', '╝'),
        ('├', '╠'),
        ('┤', '╣'),
        ('┬', '╦'),
        ('┴', '╩'),
        ('┼', '╬'),
    ];
    let double = |c| PAIRS.iter().find(|(one, _)| *one == c).map_or(c, |p| p.1);
    line.chars().map(double).collect()
}

const HELP: &[(&str, &str)] = &[
    ("Mouse 1", "Clicks buttons and selects in process list."),
    ("Mouse scroll", "Scrolls the process list."),
    ("Tab", "Shows apps instead of processes, and again heat."),
    ("Esc, m", "Toggles main menu."),
    ("p", "Cycle view presets forwards."),
    ("shift + p", "Cycle view presets backwards."),
    ("1", "Toggle CPU box."),
    ("2", "Toggle MEM box."),
    ("3", "Toggle NET box."),
    ("4", "Toggle PROC box."),
    ("5 to 0", "Toggle GPU boxes."),
    ("d", "Toggle disks view in MEM box."),
    ("F2, o", "Shows where options are."),
    ("F1, ?, h", "Shows this window."),
    ("ctrl + z", "Sleep program and put in background."),
    ("ctrl + r", "Reloads config file from disk."),
    ("q, ctrl + c", "Quits program."),
    ("+, -", "Add/Subtract 100ms to/from update timer."),
    ("Up, Down", "Select in process list."),
    ("Enter", "Show detailed information for selected process."),
    (
        "Spacebar",
        "Expand/collapse the selected process in tree view.",
    ),
    ("C", "Expand/collapse the selected process' children."),
    ("Pg Up, Pg Down", "Jump 1 page in process list."),
    ("Home, End", "Jump to first or last page in process list."),
    ("Left, Right", "Select previous/next sorting column."),
    ("b, n", "Select previous/next network device."),
    ("i", "Toggle disks io mode with big graphs."),
    ("z", "Toggle totals reset for current network device."),
    ("a", "Toggle auto scaling for the network graphs."),
    ("y", "Toggle synced scaling mode for network graphs."),
    ("f, /", "To enter a process filter. Start with ! for regex."),
    ("F", "Follow selected process."),
    ("u", "Pause process list."),
    ("delete", "Clear any entered filter."),
    ("c", "Toggle per-core cpu usage of processes."),
    ("r", "Reverse sorting order in processes box."),
    ("e", "Toggle processes tree view."),
    ("E", "Collapse/expand all processes in tree view."),
    ("%", "Toggles memory display mode in processes box."),
    (
        "Selected +, -",
        "Expand/collapse the selected process in tree view.",
    ),
    (
        "Selected t",
        "Terminate selected process with SIGTERM - 15.",
    ),
    ("Selected k", "Kill selected process with SIGKILL - 9."),
    ("Selected s", "Select or enter signal to send to process."),
    ("Selected N", "Select new nice value for selected process."),
];
/// Two of them are for moving, with keys as in vim.
const VIM_HELP: [(&str, &str); 2] = [("F1, ?, h", "F1, ?, H"), ("Selected k", "Selected K")];

pub fn draw(c: &mut Canvas, m: &Monitor, open: &Open) {
    let hasty = open.hasty;
    match &open.dialog {
        Dialog::Menu { at } => menu(c, *at),
        Dialog::Help { page } => help(c, *page, m.look.settings.vim_keys),
        Dialog::Options => {
            let keys = [("ctrl + r", "to read it again.")];
            let text = ["Options are those of btop, in", "~/.config/btop/btop.conf"];
            notice(c, "options", &text, &keys);
        }
        Dialog::NoRoom => {
            let text = ["Terminal size too small to", "display all of these boxes!"];
            notice(c, "error", &text, &[]);
        }
        Dialog::Failed(why) => notice(c, "error", &[why], &[]),
        Dialog::Confirm {
            target,
            name,
            signal,
            yes,
        } => confirm(c, (*target, name), *signal, *yes, hasty),
        Dialog::Signals {
            target,
            name,
            signal,
        } => signals(c, (*target, name), *signal, hasty),
        Dialog::Nice {
            target,
            name,
            nice,
            typed,
        } => {
            let value = if typed.is_empty() {
                nice.to_string()
            } else {
                typed.clone()
            };
            renice(c, (*target, name), &value, hasty);
        }
    }
}

/// Where something begins that is in the middle. Like btop, a little before it.
fn middle(all: u16, own: u16) -> u16 {
    (all / 2).saturating_sub(own / 2 + 1)
}

/// A box in the middle of the screen, or as much of one as there is room for. `right`:
/// so much further to the right, as btop has some of them.
fn window(c: &mut Canvas, (width, height): (u16, u16), right: u16, title: &str) -> Rect {
    let all = c.to.area;
    let (width, height) = (width.min(all.width), height.min(all.height));
    let x = (middle(all.width, width) + right).min(all.width - width);
    let y = middle(all.height, height);
    let area = Rect::new(x, y, width, height);
    c.clear(area);
    let titles = Titles {
        top: title,
        ..Titles::default()
    };
    c.frame(area, c.theme.key, titles);
    area
}

type Words<'a> = &'a [(&'a str, Color, bool)];

/// A line in the middle of it. Nothing where there is no line.
fn centered(c: &mut Canvas, area: Rect, line: u16, words: Words) {
    if line + 1 >= area.height {
        return;
    }
    let long: usize = words.iter().map(|w| columns(w.0)).sum();
    let blank = area.width.saturating_sub(long as u16 + 2);
    let mut pen = c.pen(area.x + 1 + blank.div_ceil(2), area.y + line);
    pen.until(area.right() - 1);
    for (word, color, bold) in words {
        pen.color(*color).bold_if(*bold).text(word);
    }
}

/// Keys and what they do, with the line between them at the same place.
fn keys(c: &mut Canvas, area: Rect, line: u16, left: u16, keys: &[(&str, &str)]) {
    let t = c.theme;
    for (line, (key, what)) in (line..area.height.saturating_sub(1)).zip(keys) {
        let mut pen = c.pen(area.x + 1, area.y + line);
        pen.until(area.right() - 1)
            .color(t.key)
            .bold()
            .right(key, left.into());
        pen.thin().color(t.text).text(" | ").text(what);
    }
}

fn who(target: ProcKey, name: &str, room: usize) -> String {
    format!("{} ({})", target.pid, cut(name, room))
}

const TOO_SOON: &str = "That came too soon to count.";

fn banner(c: &mut Canvas, y: u16) {
    let t = c.theme;
    let x = middle(c.to.area.width, columns(BANNER[0]) as u16);
    for (i, line) in BANNER.iter().enumerate() {
        let color = at(&t.cpu, 100.0 - i as f64 * 20.0);
        c.pen(x, y + i as u16).color(color).bold().in_line(line);
    }
}

fn menu(c: &mut Canvas, at_entry: usize) {
    let (t, all) = (c.theme, c.to.area);
    let entries = Entry::ALL.len() as u16;
    let height = BANNER.len() as u16 + 1 + entries * 3;
    // Without the banner if there is no room for both.
    let whole = all.height >= height;
    let height = if whole { height } else { entries * 3 };
    // Where btop has it, which has one entry less.
    let y = (all.height / 2).saturating_sub(11);
    let mut y = y.min(all.height.saturating_sub(height));
    if whole {
        banner(c, y);
        y += BANNER.len() as u16 + 1;
    }
    for (i, entry) in Entry::ALL.into_iter().enumerate() {
        let letters = lettering(entry);
        let width = columns(letters[0]) as u16;
        let x = middle(all.width, width);
        for (line, text) in letters.iter().enumerate() {
            let selected = i == at_entry;
            let color = if selected {
                at(&t.cpu, 100.0 - line as f64 * 35.0)
            } else {
                at(&t.near, line as f64 * 30.0)
            };
            let text = if selected {
                doubled(text)
            } else {
                text.to_string()
            };
            c.pen(x, y + line as u16).color(color).bold().text(&text);
        }
        let choose = Command::Answer(Answer::Choose(i));
        c.buttons.push((Rect::new(x, y, width, 3), choose));
        y += 3;
    }
}

fn help(c: &mut Canvas, page: isize, vim: bool) {
    let (t, all) = (c.theme, c.to.area);
    // The banner goes first if there is little room.
    let top = if all.height >= 20 {
        BANNER.len() as u16
    } else {
        0
    };
    let height = (HELP.len() as u16 + 3).min(all.height - top);
    let y = middle(all.height, top + height);
    if top > 0 {
        banner(c, y);
    }
    let width = 78.min(all.width);
    let area = Rect::new(middle(all.width, width), y + top, width, height);
    c.clear(area);
    let titles = Titles {
        top: "help",
        ..Titles::default()
    };
    c.frame(area, t.key, titles);
    let lines = usize::from(height.saturating_sub(3)).max(1);
    let pages = HELP.len().div_ceil(lines);
    let page = page.rem_euclid(pages as isize) as usize;
    if pages > 1 {
        let text = format!(" page {}/{pages} ", page + 1);
        let words = [("↑", t.key), (&text, t.title), ("↓", t.key)];
        c.gap((area.x + 2, area.bottom() - 1), t.key, BELOW, &words, true);
    }
    let mut pen = c.pen(area.x + 1, area.y + 1);
    pen.until(area.right() - 1)
        .color(t.title)
        .bold()
        .center("Key:", 20)
        .text("Description:");
    for (i, (key, what)) in HELP.iter().skip(page * lines).take(lines).enumerate() {
        let other = VIM_HELP.iter().find(|(k, _)| vim && k == key);
        let key = other.map_or(*key, |(_, k)| k);
        let mut pen = c.pen(area.x + 1, area.y + 2 + i as u16);
        pen.until(area.right() - 1)
            .color(t.key)
            .bold()
            .center(key, 20);
        pen.thin().color(t.text).text(what);
    }
}

/// Buttons side by side, and which of them enter stands for.
fn buttons(c: &mut Canvas, area: Rect, y: u16, names: &[&str], selected: usize) {
    let t = c.theme;
    let wide = |name: &str| name.len() as u16 + 10;
    let all: u16 = names.iter().map(|n| wide(n)).sum();
    let gaps = 2 * (names.len() as u16 - 1);
    let mut x = area.x + area.width.saturating_sub(all + gaps).div_ceil(2);
    for (i, name) in names.iter().enumerate() {
        let on = i == selected;
        let button = Rect::new(x, y, wide(name), 3);
        let fits = button.right() < area.right() && button.bottom() < area.bottom();
        if fits {
            let line = if on { t.key } else { t.line };
            c.frame(button, line, Titles::default());
            let color = if on { t.title } else { t.text };
            c.pen(x + 1, y + 1)
                .color(color)
                .bold_if(on)
                .center(name, (button.width - 2).into());
            c.buttons.push((button, Command::Answer(Answer::Choose(i))));
        }
        x = button.right() + 2;
    }
}

fn notice(c: &mut Canvas, title: &str, text: &[&str], hints: &[(&str, &str)]) {
    let t = c.theme;
    let long = text.iter().map(|l| columns(l)).max().unwrap_or(0) as u16;
    let lines = (text.len() + hints.len()) as u16;
    let area = window(c, ((long + 6).max(50), lines + 7), 0, title);
    let mut line = 2;
    for text in text {
        let room = usize::from(area.width.saturating_sub(4));
        centered(c, area, line, &[(cut(text, room), t.text, false)]);
        line += 1;
    }
    for (key, what) in hints {
        let words = [
            (*key, t.key, true),
            (" ", t.text, false),
            (*what, t.text, false),
        ];
        centered(c, area, line, &words);
        line += 1;
    }
    buttons(
        c,
        area,
        (area.y + line + 1).min(area.bottom().saturating_sub(4)),
        &["Ok"],
        0,
    );
}

fn signal_name(signal: i32) -> Option<&'static str> {
    sys::signals()
        .iter()
        .find(|(n, _)| *n == signal)
        .map(|s| s.1)
}

fn confirm(c: &mut Canvas, target: (ProcKey, &str), signal: i32, yes: bool, hasty: bool) {
    let t = c.theme;
    let name = signal_name(signal);
    let area = window(c, (50, 9), 0, name.unwrap_or("signal"));
    let number = signal.to_string();
    let name = name.map_or(String::new(), |n| format!(" ({n})"));
    let words = [
        ("Send signal: ", t.text, true),
        (&number, t.key, false),
        (&name, t.text, false),
    ];
    centered(c, area, 2, &words);
    let pid = target.0.pid.to_string();
    let name = format!(" ({})", cut(target.1, 16));
    let words = [
        ("To PID: ", t.text, true),
        (&pid, t.key, false),
        (&name, t.text, false),
    ];
    centered(c, area, 3, &words);
    if hasty {
        centered(c, area, 4, &[(TOO_SOON, t.cpu[100], false)]);
    }
    buttons(
        c,
        area,
        area.bottom().saturating_sub(4),
        &["Yes", "No"],
        usize::from(!yes),
    );
}

/// A line to type a number in.
fn field(c: &mut Canvas, area: Rect, line: u16, left: u16, name: &str, value: &str) {
    let t = c.theme;
    let mut pen = c.pen(area.x + 1, area.y + line);
    pen.until(area.right() - 1).right(name, left.into());
    pen.color(t.key).text(value).color(t.text).text("█");
}

fn signals(c: &mut Canvas, target: (ProcKey, &str), signal: Option<i32>, hasty: bool) {
    const CELL: u16 = 15;
    let (t, all) = (c.theme, sys::signals());
    let rows = all.len().div_ceil(COLUMNS) as u16;
    let (width, height) = (COLUMNS as u16 * CELL + 3, rows + 13);
    // The numbers alone if there is no room for the names.
    let fits = c.to.area.width >= width && c.to.area.height >= height;
    let (width, height) = if fits {
        (width, height)
    } else {
        (width.min(60), 12)
    };
    let area = window(c, (width, height), 1, "signals");
    let text = format!("Send signal to PID {}", who(target.0, target.1, 30));
    centered(c, area, 2, &[(&text, t.title, true)]);
    let mut value = signal.map_or(String::new(), |n| n.to_string());
    let name = signal.and_then(signal_name).filter(|_| !fits);
    if let Some(name) = name {
        value += &format!(" {name}");
    }
    field(
        c,
        area,
        4,
        width.saturating_sub(2) * 48 / 76,
        "Enter signal number: ",
        &value,
    );
    let mut line = 6;
    if fits {
        for (i, (number, name)) in all.iter().enumerate() {
            let x = area.x + 2 + (i % COLUMNS) as u16 * CELL;
            let y = area.y + line + (i / COLUMNS) as u16;
            let mut pen = c.pen(x, y);
            let name = format!("({name})");
            if Some(*number) == signal {
                pen.color(t.selected_fg).on(t.selected_bg).bold();
                pen.left(&number.to_string(), 3).left(&name, 12);
            } else {
                pen.color(t.key)
                    .left(&number.to_string(), 3)
                    .color(t.text)
                    .left(&name, 12);
            }
            let choose = Command::Answer(Answer::Choose(i));
            c.buttons.push((Rect::new(x, y, CELL, 1), choose));
        }
        line += rows + 1;
    }
    if hasty {
        centered(c, area, line - 1, &[(TOO_SOON, t.cpu[100], false)]);
    }
    let hints = [
        ("↑ ↓ ← →", "To choose signal."),
        ("0-9", "Enter manually."),
        ("ENTER", "To send signal."),
        ("ESC or \"q\"", "To abort."),
    ];
    keys(c, area, line, width.saturating_sub(2) * 33 / 76, &hints);
}

fn renice(c: &mut Canvas, target: (ProcKey, &str), value: &str, hasty: bool) {
    let t = c.theme;
    let area = window(c, (50, 13), 2, "renice");
    let text = format!("Renice PID {}", who(target.0, target.1, 15));
    centered(c, area, 2, &[(&text, t.title, true)]);
    field(
        c,
        area,
        4,
        area.width.saturating_sub(2) * 30 / 48,
        "Enter nice value: ",
        value,
    );
    if hasty {
        centered(c, area, 5, &[(TOO_SOON, t.cpu[100], false)]);
    }
    let hints = [
        ("↑ ↓", "To change value."),
        ("← →", "To change value by 5."),
        ("0-9", "Enter manually."),
        ("ENTER", "To set nice value."),
        ("ESC or 'q'", "To abort."),
    ];
    keys(c, area, 7, area.width.saturating_sub(2) * 20 / 48, &hints);
}
