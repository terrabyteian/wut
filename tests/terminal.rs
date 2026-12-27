//! The whole program, run the way people run it: in a terminal, and in a pipe.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::{Duration, Instant};

const WUT: &str = env!("CARGO_BIN_EXE_wut");
const LEAVE: &str = "\x1b[?1049l";
const SHOW_CURSOR: &str = "\x1b[?25h";
const MARK_PASTE: &str = "\x1b[?2004h";
const DO_NOT_MARK_PASTE: &str = "\x1b[?2004l";

/// wut in a terminal of its own.
struct Terminal {
    child: Child,
    /// Our end, and the only lasting hold on it: dropping this closes the terminal.
    keys: Arc<File>,
    screen: Receiver<Vec<u8>>,
    seen: String,
    before: libc::termios,
    /// Kept open: the settings of a terminal go with its last user.
    user: OwnedFd,
}

fn settings(fd: &OwnedFd) -> libc::termios {
    // SAFETY: zeroed is valid for termios, and the pointer is to a local.
    unsafe {
        let mut t = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(fd.as_raw_fd(), &mut t), 0);
        t
    }
}

/// A new size for the terminal that this is our end of.
fn resize(ours: &File, cols: u16) {
    let size = libc::winsize {
        ws_row: 30,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: the pointer is to a local.
    let rc = unsafe { libc::ioctl(ours.as_raw_fd(), libc::TIOCSWINSZ as _, &raw const size) };
    assert_eq!(rc, 0);
}

/// Waits for something to read, but never long.
fn readable(file: &File) -> bool {
    let mut p = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one entry, and the pointer is to a local.
    unsafe { libc::poll(&mut p, 1, 20) > 0 }
}

impl Terminal {
    fn open(args: &[&str]) -> Self {
        let mut command = Command::new(WUT);
        command.args(args);
        Terminal::start(command, false)
    }

    /// wut as the child of a shell that owns the terminal. How wut ended is written to
    /// the shell's stderr by a second one, which outlives the hangup.
    fn open_in_shell(args: &str) -> Self {
        let mut command = Command::new("/bin/sh");
        let script = format!("(trap '' HUP; \"$0\" {args} 2>&1; echo $? >&2); :");
        command.args(["-c", &script, WUT]);
        Terminal::start(command, true)
    }

    fn start(mut command: Command, shell: bool) -> Self {
        let (mut ours, mut theirs) = (0, 0);
        let mut size = libc::winsize {
            ws_row: 30,
            ws_col: 130,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        // SAFETY: pointers to locals; both descriptors are owned from here on.
        let (ours, theirs) = unsafe {
            let null = std::ptr::null_mut();
            let rc = libc::openpty(&mut ours, &mut theirs, null, null.cast(), &raw mut size);
            assert_eq!(rc, 0);
            for fd in [ours, theirs] {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
        };
        let before = settings(&theirs);
        let end = || Stdio::from(theirs.try_clone().unwrap());
        command.stdin(end()).stdout(end());
        command.stderr(if shell { Stdio::piped() } else { end() });
        // A session of its own, or wut could reach the terminal the tests are run in: it
        // turns to /dev/tty when its own is gone.
        // SAFETY: only calls that are allowed between fork and exec, on locals.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if shell {
                    if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    // Held back, so that wut has to find out without it. So it does on
                    // macOS; the usual shell on Linux lets the signal through again.
                    let mut held = std::mem::zeroed();
                    libc::sigemptyset(&mut held);
                    libc::sigaddset(&mut held, libc::SIGHUP);
                    libc::sigprocmask(libc::SIG_BLOCK, &held, std::ptr::null_mut());
                }
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        let keys = Arc::new(File::from(ours));
        let out = Arc::downgrade(&keys);
        let (tx, screen) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 1 << 16];
            while let Some(out) = out.upgrade() {
                if !readable(&out) {
                    continue;
                }
                match (&*out).read(&mut buf) {
                    Ok(n @ 1..) if tx.send(buf[..n].to_vec()).is_ok() => {}
                    _ => return,
                }
            }
        });
        Terminal {
            child,
            keys,
            screen,
            seen: String::new(),
            before,
            user: theirs,
        }
    }

    /// Waits until this has been written since the last call.
    #[track_caller]
    fn wait_for(&mut self, what: &str) {
        let end = Instant::now() + Duration::from_secs(15);
        while !self.seen.contains(what) {
            let left = end.saturating_duration_since(Instant::now());
            match self.screen.recv_timeout(left) {
                Ok(bytes) => self.seen.push_str(&String::from_utf8_lossy(&bytes)),
                Err(_) => panic!("no {what:?} in {:?}", self.seen),
            }
        }
        self.seen.clear();
    }

    /// Waits until this is on the screen. Only cells that change are written, so what
    /// came about over several frames never arrives in one piece. In another size, all
    /// of the screen is written again.
    #[track_caller]
    fn wait_to_see(&mut self, what: &str) {
        let end = Instant::now() + Duration::from_secs(15);
        self.seen.clear();
        for cols in [131, 130].into_iter().cycle() {
            assert!(Instant::now() < end, "no {what:?} in {:?}", self.seen);
            resize(&self.keys, cols);
            let next = Instant::now() + Duration::from_millis(500);
            let left = || next.saturating_duration_since(Instant::now());
            while let Ok(bytes) = self.screen.recv_timeout(left()) {
                self.seen.push_str(&String::from_utf8_lossy(&bytes));
                if self.seen.contains(what) {
                    self.seen.clear();
                    return;
                }
            }
        }
    }

    fn press(&mut self, keys: &str) {
        (&*self.keys).write_all(keys.as_bytes()).unwrap();
    }

    /// Closes the window: when this returns, the terminal is gone.
    fn close(&mut self) {
        self.keys = Arc::new(File::open("/dev/null").unwrap());
        while self.screen.recv().is_ok() {} // until the reader has let go of it too
    }

    /// Waits until it has ended by itself.
    #[track_caller]
    fn status(&mut self) -> ExitStatus {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < end, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// It ends well, and leaves the terminal as it was.
    #[track_caller]
    fn gives_the_terminal_back(mut self) {
        let status = self.status();
        assert!(status.success(), "{status}");
        while let Ok(bytes) = self.screen.recv_timeout(Duration::from_millis(200)) {
            self.seen.push_str(&String::from_utf8_lossy(&bytes));
        }
        for undone in [LEAVE, SHOW_CURSOR, DO_NOT_MARK_PASTE] {
            assert!(self.seen.contains(undone), "no {undone:?}");
        }
        let after = settings(&self.user);
        assert_eq!(after.c_lflag, self.before.c_lflag);
        assert_eq!(after.c_iflag, self.before.c_iflag);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Gone with the test, however that ends.
struct Bystander(Child);

impl Drop for Bystander {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(args: &[&str]) -> Output {
    let mut command = Command::new(WUT);
    command.args(args).stdin(Stdio::null()).output().unwrap()
}

#[test]
fn keys_switch_panes_and_quit() {
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_for("Most memory");
    t.press("t");
    t.wait_for("Most CPU");
    t.press("t");
    t.wait_for("Most memory");
    t.press("q");
    t.gives_the_terminal_back();
}

#[test]
fn a_question_is_seen_before_it_is_answered() {
    // A process of our own, with an argument that nobody else's has.
    let name = format!("4000.{}", std::process::id());
    let mut command = Command::new("/bin/sleep");
    let mut other = Bystander(command.arg(&name).stdout(Stdio::null()).spawn().unwrap());
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_for("GB"); // the first sample, and the process is in it
    t.press(&format!("/{name}\r"));
    t.wait_to_see(&format!("“{name}”")); // from here on, there is nobody else to stop

    // As text arrives that was typed ahead, or pasted into a terminal that does not say so.
    t.press("jxy");
    t.wait_to_see(&format!("(pid {})", other.0.id()));
    std::thread::sleep(Duration::from_secs(1));
    assert_eq!(other.0.try_wait().unwrap(), None, "stopped without asking");

    // The question is still there, and now it takes an answer.
    t.press("y");
    t.wait_to_see("asked");
    let status = other.0.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGTERM));
    t.press("q");
    t.gives_the_terminal_back();
}

#[test]
fn pasted_text_is_not_taken_for_keys() {
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_for(MARK_PASTE);
    t.press("\x1b[200~q\x1b[201~");
    t.press("/\x1b[200~nobody\r\n\x1b[201~");
    t.wait_to_see("“nobody”");
    t.press("\rq");
    t.gives_the_terminal_back();
}

#[test]
fn a_signal_ends_it_like_a_key_does() {
    // Also when the next refresh is far away.
    let mut t = Terminal::open(&["-t", "--interval", "10000"]);
    t.wait_for("Most CPU");
    // SAFETY: takes plain integers.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) };
    t.gives_the_terminal_back();
}

#[test]
fn a_closed_terminal_ends_it_like_a_key_does() {
    // It finds out from a frame that cannot be drawn.
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_for("Most memory");
    t.close();
    let status = t.status();
    assert!(status.success(), "{status}");

    // Or, when the next frame is far away, from a signal. The system sends that to
    // those whose controlling terminal it was, which this one is not.
    let mut t = Terminal::open(&["-i", "10000"]);
    t.wait_for("Most memory");
    t.close();
    // SAFETY: takes plain integers.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGHUP) };
    let status = t.status();
    assert!(status.success(), "{status}");
}

#[test]
fn it_ends_well_when_the_shell_goes_first() {
    let mut t = Terminal::open_in_shell("-i 100");
    t.wait_for("Most memory");
    // On macOS this alone takes the terminal away, and with other errors than closing it.
    t.child.kill().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    t.close();
    let mut said = t.child.stderr.take().unwrap();
    let (tx, status) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = said.read_to_string(&mut text);
        let _ = tx.send(text);
    });
    let status = status.recv_timeout(Duration::from_secs(10));
    // SAFETY: takes plain integers. The shell has not been waited for, so the group is ours.
    unsafe { libc::kill(-(t.child.id() as i32), libc::SIGKILL) };
    assert_eq!(status.as_deref(), Ok("0\n"));
}

#[test]
fn the_report_has_rates_whatever_the_interval() {
    let out = run(&["--once", "--interval", "10000"]);
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(out.status.success(), "{text}");
    let mut lines = text.lines();
    assert!(lines.next().unwrap().contains("CPU"), "{text}");
    let heading = lines.position(|l| l.ends_with("APP")).expect("a table");
    assert!(heading > 3, "{text}");
    assert!(lines.any(|l| l.contains('%')), "nobody has a rate:\n{text}");
}

#[test]
fn it_says_what_it_needs() {
    let out = run(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--once"));
    let out = run(&["--nonsense"]);
    assert_eq!((out.status.code(), out.stdout.len()), (Some(2), 0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--nonsense"));
    let version = String::from_utf8(run(&["--version"]).stdout).unwrap();
    assert_eq!(version, format!("wut {}\n", env!("CARGO_PKG_VERSION")));
    assert!(String::from_utf8_lossy(&run(&["--help"]).stdout).contains("--interval"));
}
