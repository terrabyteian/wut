//! What can be open over the panels: a menu, help, and questions about a process.
//! What keys do in them. How they look is in `draw::dialog`.

use std::sync::Arc;
use std::time::Instant;

use crossterm::event::KeyCode;

use crate::app::READ_FIRST;
use crate::sys::{self, ProcKey};

/// Signals are listed in so many columns.
pub const COLUMNS: usize = 5;
const NICEST: i32 = 19;
const LEAST_NICE: i32 = -20;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Entry {
    Apps,
    Heat,
    Help,
    Quit,
}

impl Entry {
    pub const ALL: [Entry; 4] = [Entry::Apps, Entry::Heat, Entry::Help, Entry::Quit];
}

pub enum Dialog {
    Menu {
        at: usize,
    },
    /// Any number: how many pages there are depends on the screen.
    Help {
        page: isize,
    },
    /// Where settings come from.
    Options,
    Confirm {
        target: ProcKey,
        name: Arc<str>,
        signal: i32,
        yes: bool,
    },
    Signals {
        target: ProcKey,
        name: Arc<str>,
        signal: Option<i32>,
    },
    Nice {
        target: ProcKey,
        name: Arc<str>,
        nice: i32,
        typed: String,
    },
    Failed(String),
    NoRoom,
}

/// What comes of a key or a click in a dialog.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Answer {
    Nothing,
    Close,
    /// What a key would have done.
    Press(KeyCode),
    /// One of several things to click on.
    Choose(usize),
    Menu(Entry),
    Send {
        target: ProcKey,
        signal: i32,
    },
    Renice {
        target: ProcKey,
        nice: i32,
    },
}

pub struct Open {
    pub dialog: Dialog,
    /// Since when somebody can have read it.
    seen: Option<Instant>,
    /// It was answered before that, and the answer did not count.
    pub hasty: bool,
}

impl Open {
    pub fn new(dialog: Dialog) -> Self {
        Open {
            dialog,
            seen: None,
            hasty: false,
        }
    }

    pub fn drawn(&mut self, now: Instant) {
        self.seen.get_or_insert(now);
    }

    pub fn covered(&mut self) {
        self.seen = None;
    }

    /// Clicking beside it is the same as closing it. Not if it asks something.
    pub fn closes_on_click(&self) -> bool {
        matches!(
            self.dialog,
            Dialog::Menu { .. }
                | Dialog::Help { .. }
                | Dialog::Options
                | Dialog::Failed(_)
                | Dialog::NoRoom
        )
    }

    pub fn key(&mut self, code: KeyCode, now: Instant) -> Option<Answer> {
        let answer = self.answer(code)?;
        Some(self.read_first(answer, now))
    }

    pub fn choose(&mut self, which: usize, now: Instant) -> Option<Answer> {
        let enter = KeyCode::Enter;
        let code = match &mut self.dialog {
            Dialog::Menu { at } => {
                // A second click is the one that counts, and in the grid of signals as well.
                let same = *at == which;
                *at = which;
                same.then_some(enter)?
            }
            Dialog::Signals { signal, .. } => {
                let chosen = sys::signals().get(which)?.0;
                let same = *signal == Some(chosen);
                *signal = Some(chosen);
                same.then_some(enter)?
            }
            Dialog::Confirm { .. } => KeyCode::Char(if which == 0 { 'y' } else { 'n' }),
            _ => enter,
        };
        self.key(code, now)
    }

    /// Nothing is done to a process before the question can have been read.
    fn read_first(&mut self, answer: Answer, now: Instant) -> Answer {
        let counts = !matches!(answer, Answer::Send { .. } | Answer::Renice { .. });
        let read = |t| now.saturating_duration_since(t) >= READ_FIRST;
        if counts || self.seen.is_some_and(read) {
            return answer;
        }
        self.hasty = true;
        Answer::Nothing
    }

    fn answer(&mut self, code: KeyCode) -> Option<Answer> {
        use KeyCode::{BackTab, Backspace, Char, Down, Enter, Esc, Left, PageDown, PageUp, Right};
        use KeyCode::{Tab, Up, F};
        let done = Some(Answer::Nothing);
        match &mut self.dialog {
            Dialog::Menu { at } => {
                let n = Entry::ALL.len();
                match code {
                    Esc | Char('q' | 'm') => Some(Answer::Close),
                    Enter | Char(' ') => Some(Answer::Menu(Entry::ALL[*at % n])),
                    Down | Tab | Char('j') => {
                        *at = (*at + 1) % n;
                        done
                    }
                    Up | BackTab | Char('k') => {
                        *at = (*at + n - 1) % n;
                        done
                    }
                    _ => None,
                }
            }
            Dialog::Help { page } => match code {
                Esc | Enter | Backspace | F(1) | Char('q' | 'h' | 'H' | '?' | ' ') => {
                    Some(Answer::Close)
                }
                Down | PageDown | Tab | Char('j') => {
                    *page += 1;
                    done
                }
                Up | PageUp | BackTab | Char('k') => {
                    *page -= 1;
                    done
                }
                _ => None,
            },
            Dialog::Options | Dialog::Failed(_) | Dialog::NoRoom => match code {
                Esc | Enter | Backspace | F(2) | Char('q' | 'o' | 'O' | ' ') => Some(Answer::Close),
                _ => None,
            },
            Dialog::Confirm {
                target,
                signal,
                yes,
                ..
            } => match code {
                Esc | Backspace | Char('q' | 'n' | 'N') => Some(Answer::Close),
                Enter | Char(' ') if !*yes => Some(Answer::Close),
                Enter | Char(' ' | 'y' | 'Y') => Some(Answer::Send {
                    target: *target,
                    signal: *signal,
                }),
                Left | Right | Tab | BackTab => {
                    *yes = !*yes;
                    done
                }
                _ => None,
            },
            Dialog::Signals { target, signal, .. } => {
                match code {
                    Esc | Char('q') => return Some(Answer::Close),
                    Enter | Char(' ') => {
                        return Some(signal.filter(|s| *s > 0).map_or(Answer::Nothing, |signal| {
                            Answer::Send {
                                target: *target,
                                signal,
                            }
                        }));
                    }
                    Char(c @ '0'..='9') => {
                        let digit = c as i32 - '0' as i32;
                        let before = signal.filter(|s| *s < 10).unwrap_or(0);
                        // Linux has 64, of which the later ones have no names.
                        *signal = Some((before * 10 + digit).min(64));
                    }
                    Backspace => *signal = signal.filter(|s| *s >= 10).map(|s| s / 10),
                    Up | Char('k') => *signal = step(*signal, -(COLUMNS as isize)),
                    Down | Char('j') => *signal = step(*signal, COLUMNS as isize),
                    Left | Char('h') => *signal = step(*signal, -1),
                    Right | Char('l') => *signal = step(*signal, 1),
                    _ => return None,
                }
                done
            }
            Dialog::Nice {
                target,
                nice,
                typed,
                ..
            } => {
                match code {
                    Esc | Char('q') => return Some(Answer::Close),
                    Enter | Char(' ') => {
                        return Some(Answer::Renice {
                            target: *target,
                            nice: *nice,
                        });
                    }
                    Char(c) if c.is_ascii_digit() || c == '-' && typed.is_empty() => {
                        if typed.len() < 3 {
                            typed.push(c);
                        }
                    }
                    Backspace => {
                        typed.pop();
                    }
                    Up | Down | Left | Right | Char('j' | 'k' | 'h' | 'l') => {
                        typed.clear();
                        let by = match code {
                            Up | Char('k') => 1,
                            Down | Char('j') => -1,
                            Right | Char('l') => 5,
                            _ => -5,
                        };
                        let all = NICEST - LEAST_NICE + 1;
                        *nice = (*nice - LEAST_NICE + by).rem_euclid(all) + LEAST_NICE;
                    }
                    _ => return None,
                }
                if let Ok(n) = typed.parse::<i32>() {
                    *nice = n.clamp(LEAST_NICE, NICEST);
                }
                done
            }
        }
    }
}

/// The signal so many places further in the list, and around its ends. Going up or down
/// stays in the same column.
fn step(from: Option<i32>, by: isize) -> Option<i32> {
    let all = sys::signals();
    let n = all.len() as isize;
    let at = all.iter().position(|(number, _)| Some(*number) == from);
    let Some(at) = at else {
        return Some(all.first()?.0);
    };
    let at = at as isize;
    let to = match at + by {
        to if (0..n).contains(&to) => to,
        to if by.abs() == 1 => to.rem_euclid(n),
        _ if by > 0 => at % by,
        _ => {
            let columns = -by;
            let last = (n - 1) / columns * columns + at;
            if last < n {
                last
            } else {
                last - columns
            }
        }
    };
    all.get(to as usize).map(|(number, _)| *number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const KEY: ProcKey = ProcKey {
        pid: 7,
        start_us: 1,
    };

    fn opened(dialog: Dialog) -> (Open, Instant) {
        let (mut open, now) = (Open::new(dialog), Instant::now());
        open.drawn(now);
        (open, now + READ_FIRST)
    }

    fn confirm() -> Dialog {
        Dialog::Confirm {
            target: KEY,
            name: "a".into(),
            signal: 15,
            yes: true,
        }
    }

    #[test]
    fn a_question_has_to_be_read_before_it_is_answered() {
        let (mut open, later) = opened(confirm());
        let soon = later - Duration::from_millis(1);
        let send = Answer::Send {
            target: KEY,
            signal: 15,
        };
        for code in [KeyCode::Enter, KeyCode::Char('y')] {
            assert_eq!(open.key(code, soon), Some(Answer::Nothing));
            assert!(std::mem::take(&mut open.hasty));
            assert_eq!(open.key(code, later), Some(send));
        }
        assert_eq!(open.choose(0, soon), Some(Answer::Nothing));
        assert_eq!(open.choose(0, later), Some(send));
        // No is no, at any time.
        assert_eq!(open.key(KeyCode::Esc, soon), Some(Answer::Close));
        assert_eq!(open.choose(1, soon), Some(Answer::Close));
        // Somebody was looking at something else.
        open.covered();
        assert_eq!(open.key(KeyCode::Enter, later), Some(Answer::Nothing));
        assert_eq!(
            Open::new(confirm()).key(KeyCode::Enter, later),
            Some(Answer::Nothing)
        );
    }

    #[test]
    fn enter_answers_what_is_selected() {
        let (mut open, now) = opened(confirm());
        open.key(KeyCode::Tab, now);
        assert_eq!(open.key(KeyCode::Enter, now), Some(Answer::Close));
        assert_eq!(open.key(KeyCode::Char('x'), now), None);
    }

    #[test]
    fn signals_are_typed_or_chosen() {
        let (mut open, now) = opened(Dialog::Signals {
            target: KEY,
            name: "a".into(),
            signal: None,
        });
        assert_eq!(open.key(KeyCode::Enter, now), Some(Answer::Nothing));
        let mut press = |keys: &[KeyCode]| {
            for k in keys {
                open.key(*k, now);
            }
            match open.dialog {
                Dialog::Signals { signal, .. } => signal,
                _ => None,
            }
        };
        let digit = KeyCode::Char;
        assert_eq!(press(&[digit('1'), digit('5')]), Some(15));
        assert_eq!(press(&[digit('9')]), Some(9), "a third digit begins again");
        assert_eq!(press(&[digit('9')]), Some(64));
        assert_eq!(press(&[KeyCode::Backspace]), Some(6));
        assert_eq!(press(&[KeyCode::Backspace]), None);
        assert_eq!(press(&[KeyCode::Down]), Some(1));
        assert_eq!(press(&[KeyCode::Down]), Some(6));
        assert_eq!(press(&[KeyCode::Up, KeyCode::Right]), Some(2));
        let last = sys::signals().last().map(|s| s.0);
        assert_eq!(press(&[KeyCode::Left, KeyCode::Left]), last);
        assert_eq!(press(&[KeyCode::Right]), Some(1));
        // Up and down never leave the column.
        for first in sys::signals().iter().take(COLUMNS) {
            let column = |s: Option<i32>| {
                let at = sys::signals().iter().position(|(n, _)| Some(*n) == s);
                at.map(|at| at % COLUMNS)
            };
            for by in [COLUMNS as isize, -(COLUMNS as isize)] {
                let mut at = Some(first.0);
                for _ in 0..20 {
                    let next = step(at, by);
                    assert_eq!(column(next), column(at), "{at:?} to {next:?}");
                    at = next;
                }
            }
        }
    }

    #[test]
    fn niceness_stays_in_its_range() {
        let (mut open, now) = opened(Dialog::Nice {
            target: KEY,
            name: "a".into(),
            nice: 0,
            typed: String::new(),
        });
        let mut press = |text: &str| {
            for c in text.chars() {
                let code = match c {
                    '^' => KeyCode::Up,
                    'v' => KeyCode::Down,
                    '<' => KeyCode::Left,
                    '>' => KeyCode::Right,
                    '!' => KeyCode::Backspace,
                    c => KeyCode::Char(c),
                };
                open.key(code, now);
            }
            match &open.dialog {
                Dialog::Nice { nice, .. } => *nice,
                _ => 99,
            }
        };
        assert_eq!(press("^^"), 2);
        assert_eq!(press("vvv"), -1);
        assert_eq!(press(">>>>v"), 18);
        assert_eq!(press("^^"), -20);
        assert_eq!(press("<"), 15);
        assert_eq!(press("-7"), -7);
        assert_eq!(press("!5"), -5);
        assert_eq!(press("^12"), 12);
        assert_eq!(press("^99"), 19);
        let nice = open.key(KeyCode::Enter, now);
        assert_eq!(
            nice,
            Some(Answer::Renice {
                target: KEY,
                nice: 19
            })
        );
    }

    #[test]
    fn the_menu_goes_round() {
        let (mut open, now) = opened(Dialog::Menu { at: 0 });
        assert_eq!(
            open.key(KeyCode::Enter, now),
            Some(Answer::Menu(Entry::Apps))
        );
        open.key(KeyCode::Up, now);
        assert_eq!(
            open.key(KeyCode::Enter, now),
            Some(Answer::Menu(Entry::Quit))
        );
        open.key(KeyCode::Down, now);
        assert_eq!(open.choose(1, now), None, "the first click selects");
        assert_eq!(open.choose(1, now), Some(Answer::Menu(Entry::Heat)));
    }
}
