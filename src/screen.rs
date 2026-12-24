//! Puts frames on the terminal: only the cells that changed, in one write.
//!
//! This is `ratatui::Terminal` for a program that redraws one full screen many
//! times a second and is judged by what it costs. Almost all of that screen is
//! plain one-column text, so measuring every cell as if it could be anything
//! is what there was to save.

use std::io::{self, stdout, BufWriter, Stdout};

use crossterm::cursor::Show;
use crossterm::execute;
use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::buffer::{Buffer, Cell};
use ratatui::layout::Rect;
use ratatui::text::Line;
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

pub struct Screen {
    terminal: CrosstermBackend<BufWriter<Stdout>>,
    shown: Buffer,
    next: Buffer,
}

impl Screen {
    /// Takes over the terminal; `ratatui::restore` gives it back.
    pub fn open() -> io::Result<Self> {
        drop(ratatui::try_init()?);
        // That also gives the terminal back in a panic, but not the cursor.
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let _ = execute!(stdout(), Show);
            hook(info);
        }));
        // Enough for any frame, so the terminal never shows half of one.
        let out = BufWriter::with_capacity(1 << 16, stdout());
        let mut terminal = CrosstermBackend::new(out);
        terminal.hide_cursor()?;
        Ok(Screen {
            terminal,
            shown: Buffer::default(),
            next: Buffer::default(),
        })
    }

    /// Hands the terminal back to the shell until it resumes us.
    pub fn suspend(&mut self) -> io::Result<()> {
        self.terminal.show_cursor()?;
        ratatui::restore();
        // SAFETY: stops this process until the shell resumes it.
        unsafe { libc::raise(libc::SIGTSTP) };
        enable_raw_mode()?;
        execute!(self.terminal, EnterAlternateScreen)?;
        self.terminal.hide_cursor()?;
        self.next = Buffer::default(); // so that all of it is drawn again
        Ok(())
    }

    pub fn draw(&mut self, paint: impl FnOnce(&mut Buffer)) -> io::Result<()> {
        let area = size()?;
        if area != self.next.area {
            self.terminal.clear()?;
            self.shown = Buffer::empty(area);
            self.next = Buffer::empty(area);
        }
        paint(&mut self.next);
        let changed = changes(&self.shown, &self.next);
        self.terminal.draw(changed.into_iter())?;
        Backend::flush(&mut self.terminal)?;
        std::mem::swap(&mut self.shown, &mut self.next);
        self.next.reset();
        Ok(())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        let _ = self.terminal.show_cursor();
    }
}

fn size() -> io::Result<Rect> {
    // SAFETY: zeroed is valid for winsize, and the pointer is to a local.
    let (rc, s) = unsafe {
        let mut s: libc::winsize = std::mem::zeroed();
        (
            libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut s),
            s,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Rect::new(0, 0, s.ws_col, s.ws_row))
}

/// Characters that take one column and never combine with a neighbour: nearly
/// everything wut draws. Anything else goes the long way round.
fn is_plain(c: char) -> bool {
    matches!(c, ' '..='~' | '°' | '·' | '×' | '–' | '…' | '“' | '”' | '←'..='↓' | '▾'
        | '\u{2500}'..='\u{259f}')
}

/// Columns `s` takes.
pub fn columns(s: &str) -> usize {
    if s.bytes().all(|b| (b' '..=b'~').contains(&b)) {
        return s.len();
    }
    let mut n = 0;
    if s.chars().all(|c| {
        n += 1;
        is_plain(c)
    }) {
        return n;
    }
    s.width()
}

/// Draws one line of text at the top left of `area`, cut off at its right edge.
pub fn put(line: &Line, area: Rect, buf: &mut Buffer) {
    let mut left = area.intersection(buf.area);
    if left.is_empty() || line.spans.iter().all(|s| s.content.is_empty()) {
        return;
    }
    buf.set_style(Rect { height: 1, ..left }, line.style);
    for span in &line.spans {
        if left.width == 0 {
            return;
        }
        let used = if span.content.chars().all(is_plain) {
            let start = buf.index_of(left.x, left.y);
            let cells = &mut buf.content[start..start + left.width as usize];
            let mut used = 0;
            for (cell, c) in cells.iter_mut().zip(span.content.chars()) {
                cell.set_char(c).set_style(span.style);
                used += 1;
            }
            used
        } else {
            span.render(left, buf);
            span.content.width().min(left.width as usize) as u16
        };
        left.x += used;
        left.width -= used;
    }
}

fn cell_width(cell: &Cell) -> usize {
    let s = cell.symbol();
    if s.len() == 1 {
        1
    } else {
        columns(s)
    }
}

/// `Buffer::diff`, but it only measures what is not plainly one column wide.
fn changes<'a>(shown: &Buffer, next: &'a Buffer) -> Vec<(u16, u16, &'a Cell)> {
    let mut out = Vec::new();
    // Columns still covered by a wide character: of the new frame, and of either.
    let (mut covered, mut stale) = (0usize, 0usize);
    for (i, (new, old)) in next.content.iter().zip(&shown.content).enumerate() {
        let same = new == old;
        if (!same || stale > 0) && covered == 0 {
            let (x, y) = next.pos_of(i);
            out.push((x, y, new));
        }
        let wide = cell_width(new);
        covered = wide.saturating_sub(1);
        let widest = if same {
            wide
        } else {
            wide.max(cell_width(old))
        };
        stale = stale.max(widest).saturating_sub(1);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Stylize;
    use ratatui::text::Span;

    #[test]
    fn plain_characters_are_one_column_wide() {
        let plain: Vec<char> = ('\0'..=char::MAX).filter(|c| is_plain(*c)).collect();
        assert!(plain.len() > 250);
        for c in plain {
            assert_eq!(c.to_string().width(), 1, "{c:?}");
        }
    }

    const TEXTS: [&str; 9] = [
        "",
        "plain text",
        "█▌░ 40%",
        "日本語のアプリ",
        "a日b",
        "e\u{301}te\u{301}",
        "👩‍👩‍👧 x",
        "\u{200b}zero",
        "“quoted” …–×▾",
    ];

    #[test]
    fn lines_look_the_same_as_ratatui_draws_them() {
        for a in TEXTS {
            assert_eq!(columns(a), a.width(), "{a:?}");
            for b in TEXTS {
                for w in 0..24 {
                    let line = Line::from(vec![Span::from(a).red(), Span::from(b).bold()]);
                    let line = line.italic();
                    let area = Rect::new(2, 1, w, 1);
                    let empty = Buffer::empty(Rect::new(0, 0, 20, 3));
                    let (mut ours, mut theirs) = (empty.clone(), empty);
                    put(&line, area, &mut ours);
                    (&line).render(area, &mut theirs);
                    assert_eq!(ours, theirs, "{a:?} {b:?} in {w}");
                }
            }
        }
    }

    #[test]
    fn changes_are_the_ones_ratatui_finds() {
        let frame = |text: &str, at: u16| {
            let mut b = Buffer::empty(Rect::new(0, 0, 16, 2));
            let area = Rect::new(at, 1, 16 - at, 1);
            Line::from(text).render(area, &mut b);
            b
        };
        for (a, b) in TEXTS.iter().flat_map(|a| TEXTS.map(|b| (a, b))) {
            for at in 0..3 {
                let (old, new) = (frame(a, 0), frame(b, at));
                assert_eq!(changes(&old, &new), old.diff(&new), "{a:?} → {b:?}");
            }
        }
    }
}
