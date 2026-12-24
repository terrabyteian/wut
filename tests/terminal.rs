//! The whole program, run the way people run it: in a terminal, and in a pipe.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

const WUT: &str = env!("CARGO_BIN_EXE_wut");
const LEAVE: &str = "\x1b[?1049l";
const SHOW_CURSOR: &str = "\x1b[?25h";

/// wut in a terminal of its own.
struct Terminal {
    child: Child,
    keys: File,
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

impl Terminal {
    fn open(args: &[&str]) -> Self {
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
        let mut command = Command::new(WUT);
        command.args(args).stdin(end()).stdout(end()).stderr(end());
        let child = command.spawn().unwrap();
        let keys = File::from(ours);
        let mut out = keys.try_clone().unwrap();
        let (tx, screen) = mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0; 1 << 16];
            while let Ok(n @ 1..) = out.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    return;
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

    fn press(&mut self, keys: &str) {
        self.keys.write_all(keys.as_bytes()).unwrap();
    }

    /// It ends well, and leaves the terminal as it was.
    #[track_caller]
    fn gives_the_terminal_back(mut self) {
        let end = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < end, "still running");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "{status}");
        while let Ok(bytes) = self.screen.recv_timeout(Duration::from_millis(200)) {
            self.seen.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(self.seen.contains(LEAVE) && self.seen.contains(SHOW_CURSOR));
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
fn a_signal_ends_it_like_a_key_does() {
    // Also when the next refresh is far away.
    let mut t = Terminal::open(&["-t", "--interval", "10000"]);
    t.wait_for("Most CPU");
    // SAFETY: takes plain integers.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGTERM) };
    t.gives_the_terminal_back();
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
