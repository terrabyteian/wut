//! The whole program, run the way people run it: in a terminal, and in a pipe.

use std::ffi::CStr;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const WUT: &str = env!("CARGO_BIN_EXE_wut");
const ENTER: &str = "\x1b[?1049h";
const LEAVE: &str = "\x1b[?1049l";
const SHOW_CURSOR: &str = "\x1b[?25h";
const MARK_PASTE: &str = "\x1b[?2004h";
const DO_NOT_MARK_PASTE: &str = "\x1b[?2004l";
const TAKE_MOUSE: &str = "\x1b[?1002h\x1b[?1006h";
const LEAVE_MOUSE: &str = "\x1b[?1006l\x1b[?1002l";

/// Who the terminal belongs to.
#[derive(Clone, Copy, PartialEq)]
enum Owner {
    Nobody,
    /// As with `ssh -t host wut`, or a window that runs nothing else.
    Wut,
    Shell,
}

/// wut in a terminal of its own.
struct Terminal {
    child: Child,
    /// Our end, and the only lasting hold on it: dropping this closes the terminal.
    keys: Arc<File>,
    screen: Receiver<Vec<u8>>,
    /// Whether anybody reads what is written to it.
    read: Arc<Mutex<bool>>,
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

/// Without the files of other tests. A new terminal is open to every child for a moment, and
/// whatever is started in that moment would keep it from closing.
fn with_its_own_files(command: &mut Command) -> &mut Command {
    // SAFETY: a call that is allowed between fork and exec, on plain integers. It fails
    // where nothing is open.
    unsafe {
        command.pre_exec(|| {
            for fd in 3..1024 {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            Ok(())
        })
    }
}

impl Terminal {
    fn open(args: &[&str]) -> Self {
        let mut command = Command::new(WUT);
        command.args(args);
        Terminal::start(command, Owner::Nobody)
    }

    /// A shell that owns the terminal, and runs this with wut as `$0`. What it writes to
    /// its stderr does not go to the terminal.
    fn open_in_shell(shell: &str, script: &str) -> Self {
        let mut command = Command::new(shell);
        command.args(["-c", script, WUT]);
        Terminal::start(command, Owner::Shell)
    }

    /// The lines that such a script writes to stderr.
    fn said(&mut self) -> Receiver<String> {
        let said = BufReader::new(self.child.stderr.take().unwrap());
        let (tx, lines) = mpsc::channel();
        std::thread::spawn(move || {
            for line in said.lines().map_while(Result::ok) {
                let _ = tx.send(line);
            }
        });
        lines
    }

    fn start(mut command: Command, owner: Owner) -> Self {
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
            // macOS fails now and then while others are opened and closed.
            let mut tries = 0;
            while libc::openpty(&mut ours, &mut theirs, null, null.cast(), &raw mut size) != 0 {
                tries += 1;
                assert!(tries < 50, "{}", std::io::Error::last_os_error());
                std::thread::sleep(Duration::from_millis(20));
            }
            for fd in [ours, theirs] {
                libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
            }
            (OwnedFd::from_raw_fd(ours), OwnedFd::from_raw_fd(theirs))
        };
        let before = settings(&theirs);
        with_its_own_files(&mut command);
        // Without the settings of whoever runs the tests.
        command.env("XDG_CONFIG_HOME", "/nonexistent");
        let end = || Stdio::from(theirs.try_clone().unwrap());
        command.stdin(end()).stdout(end());
        command.stderr(match owner {
            Owner::Shell => Stdio::piped(),
            _ => end(),
        });
        // A session of its own, or wut could reach the terminal the tests are run in: it
        // turns to /dev/tty when its own is gone.
        // SAFETY: only calls that are allowed between fork and exec, on locals.
        unsafe {
            command.pre_exec(move || {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if owner != Owner::Nobody && libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if owner == Owner::Shell {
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
        let read = Arc::new(Mutex::new(true));
        let reads = read.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 1 << 16];
            while let Some(out) = out.upgrade() {
                if !readable(&out) {
                    continue;
                }
                let reads = reads.lock().unwrap();
                if !*reads {
                    drop(reads);
                    std::thread::sleep(Duration::from_millis(20));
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
            read,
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

    /// Nobody reads any more, as when the network is gone or the window hangs. When this
    /// returns, the terminal takes nothing more: how much fits differs between systems,
    /// so it is filled up from here.
    fn stall(&self) {
        *self.read.lock().unwrap() = false;
        let mut name = [0; 128];
        // SAFETY: a local buffer and its length; what is in it then is a string.
        let name = unsafe {
            let rc = libc::ttyname_r(self.user.as_raw_fd(), name.as_mut_ptr(), name.len());
            assert_eq!(rc, 0);
            CStr::from_ptr(name.as_ptr()).to_str().unwrap()
        };
        // Opened anew, or wut's own writes would no longer wait either.
        let flags = libc::O_NONBLOCK | libc::O_NOCTTY;
        let mut options = OpenOptions::new();
        let mut filler = options.write(true).custom_flags(flags).open(name).unwrap();
        // The system may still be moving on what it has, which makes room again.
        let mut full = 0;
        while full < 10 {
            match filler.write(&[b' '; 256]) {
                Ok(n) if n > 0 => full = 0,
                Ok(_) => panic!("nothing written, and no error"),
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::WouldBlock);
                    full += 1;
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: takes plain integers.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    /// Closes the window: when this returns, the terminal is gone.
    fn close(&mut self) {
        self.keys = Arc::new(File::open("/dev/null").unwrap());
        while self.screen.recv().is_ok() {} // until the reader has let go of it too
    }

    /// Waits until it has ended by itself.
    #[track_caller]
    fn status(&mut self) -> ExitStatus {
        self.status_by(Instant::now() + Duration::from_secs(10))
    }

    #[track_caller]
    fn status_by(&mut self, end: Instant) -> ExitStatus {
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
        for undone in [LEAVE, SHOW_CURSOR, DO_NOT_MARK_PASTE, LEAVE_MOUSE] {
            assert!(self.seen.contains(undone), "no {undone:?}");
        }
        let after = settings(&self.user);
        // PENDIN is no setting: macOS notes there that keys were typed in the other mode.
        assert_eq!(after.c_lflag & !libc::PENDIN, self.before.c_lflag);
        assert_eq!(after.c_iflag, self.before.c_iflag);
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.close(); // macOS does not let a program go while its terminal is full
        let _ = self.child.wait();
    }
}

/// Gone with the test, however that ends.
struct Bystander(Child);

impl Bystander {
    fn runs(&mut self) -> bool {
        self.0.try_wait().unwrap().is_none()
    }

    /// The signal that it ends by, and soon.
    #[track_caller]
    fn ended_by(&mut self) -> Option<i32> {
        let end = Instant::now() + Duration::from_secs(5);
        while self.runs() {
            assert!(Instant::now() < end, "still running");
            std::thread::sleep(Duration::from_millis(20));
        }
        self.0.wait().unwrap().signal()
    }
}

/// A program with a name that nobody else's has, so that its row in wut has only processes
/// of the test: whatever wut gets wrong about a row, nobody else is stopped.
struct Program {
    name: String,
    path: PathBuf,
}

impl Program {
    /// `tag` tells the tests apart. Of one length, so that no name is a part of another, and
    /// no longer than Linux keeps them.
    fn new(tag: &str) -> Self {
        let me = std::env::current_exe().unwrap();
        let name = format!("{tag}-{:07}", std::process::id());
        let path = me.with_file_name(&name);
        // By another process: Linux starts no program that is open for writing, which a
        // child of another test could have inherited.
        assert!(Command::new("cp")
            .args([&me, &path])
            .status()
            .unwrap()
            .success());
        Program { name, path }
    }

    /// What finds those that were started with this word, and nobody else.
    fn filter(&self, word: &str) -> String {
        format!("{}.{word}", self.name)
    }

    fn start(&self, word: &str) -> Bystander {
        let mut command = Command::new(&self.path);
        command.args(["waits", &self.filter(word), "--exact", "--ignored"]);
        command.stdin(Stdio::null());
        command.stdout(Stdio::null()).stderr(Stdio::null());
        Bystander(with_its_own_files(&mut command).spawn().unwrap())
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// What a `Program` does.
#[test]
#[ignore = "only waits"]
fn waits() {
    std::thread::sleep(Duration::from_secs(120));
}

impl Drop for Bystander {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run(args: &[&str]) -> Output {
    let mut command = Command::new(WUT);
    let command = with_its_own_files(command.args(args));
    command.stdin(Stdio::null()).output().unwrap()
}

#[test]
fn keys_switch_panes_and_quit() {
    let mut t = Terminal::open(&["-a", "-i", "100"]);
    t.wait_for("Most memory");
    t.press("t");
    t.wait_for("Most CPU");
    t.press("t");
    t.wait_for("Most memory");
    t.press("q");
    t.gives_the_terminal_back();
}

#[test]
fn it_begins_with_processes_and_takes_the_mouse_there() {
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_for(TAKE_MOUSE);
    t.wait_to_see("Pid: Program:");
    t.press("\x1b[<0;12;1M\x1b[<0;12;1m"); // on "menu", which is a button
    t.wait_to_see("├─┤├┤ │  ├─┘"); // "help", in large letters
    t.press("m");
    t.wait_to_see("Pid: Program:");
    t.press("\t");
    t.wait_for(LEAVE_MOUSE); // text can be selected again
    t.wait_to_see("Most memory");
    t.press("\t");
    t.wait_to_see("Most CPU");
    t.press("\t");
    t.wait_for(TAKE_MOUSE);
    t.wait_to_see("Pid: Program:");
    t.press("q");
    t.gives_the_terminal_back();
}

#[test]
fn a_process_is_only_sent_a_signal_when_that_was_confirmed() {
    let program = Program::new("term");
    let (mut one, mut other) = (program.start("go"), program.start("stay"));
    let mut t = Terminal::open(&["-i", "100"]);
    t.wait_to_see("Pid: Program:");
    let filter = program.filter("go");
    t.press(&format!("f{filter}\r"));
    t.wait_to_see("0/1\x1b"); // none of one is selected, and nobody else is there to stop
    t.press("\x1b[B"); // down
    t.wait_to_see("1/1\x1b");
    t.press("ty"); // the answer is ahead of the question
    t.wait_to_see("To PID: ");
    std::thread::sleep(Duration::from_secs(1)); // to read it
    assert!(one.runs(), "stopped without asking");
    t.press("y");
    assert_eq!(one.ended_by(), Some(libc::SIGTERM));
    t.press("q");
    t.gives_the_terminal_back();
    assert!(other.runs(), "stopped, and nobody was asked about it");
}

/// wut with a filter that leaves only what was started with "go", and a question about it.
#[track_caller]
fn ask_to_stop(program: &Program, keys: &str, question: &str) -> Terminal {
    let filter = program.filter("go");
    let mut t = Terminal::open(&["-a", "-i", "100"]);
    t.wait_for("GB"); // the first sample, and the processes are in it
    t.press(&format!("/{filter}\r"));
    t.wait_to_see(&format!("“{filter}”")); // from here on, there is nobody else to stop
    t.press(keys);
    t.wait_to_see(question);
    std::thread::sleep(Duration::from_secs(1)); // to read it
    t
}

#[test]
fn a_question_is_seen_before_it_is_answered() {
    let program = Program::new("ask");
    let (mut one, mut other) = (program.start("go"), program.start("stay"));
    // As text arrives that was typed ahead, or pasted into a terminal that does not say so.
    let mut t = ask_to_stop(&program, "jxy", &format!("(pid {})", one.0.id()));
    assert!(one.runs(), "stopped without asking");

    // The question is still there, and now it takes an answer.
    t.press("y");
    t.wait_to_see("asked");
    assert_eq!(one.ended_by(), Some(libc::SIGTERM));
    t.press("q");
    t.gives_the_terminal_back();
    assert!(other.runs(), "stopped, and nobody was asked about it");
}

#[test]
fn all_that_were_asked_about_can_be_forced_to_end() {
    let program = Program::new("force");
    let mut two = [program.start("go"), program.start("go")];
    let mut other = program.start("stay");
    let question = format!("all 2 processes of {}", program.name);
    let mut t = ask_to_stop(&program, "jx", &question);
    t.press("f");
    t.wait_to_see("killed");
    for one in &mut two {
        assert_eq!(one.ended_by(), Some(libc::SIGKILL));
    }
    t.press("q");
    t.gives_the_terminal_back();
    assert!(other.runs(), "stopped, and nobody was asked about it");
}

#[test]
fn it_says_who_could_not_be_stopped() {
    let program = Program::new("fail");
    let (mut one, mut two) = (program.start("go"), program.start("go"));
    let question = format!("all 2 processes of {}", program.name);
    let mut t = ask_to_stop(&program, "jx", &question);
    one.0.kill().unwrap();
    one.0.wait().unwrap(); // it was in the question, and is gone at the answer
    t.press("y");
    t.wait_to_see("failed:");
    assert_eq!(two.ended_by(), Some(libc::SIGTERM));
    t.press("q");
    t.gives_the_terminal_back();
}

#[test]
fn pasted_text_is_not_taken_for_keys() {
    let mut t = Terminal::open(&["-a", "-i", "100"]);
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
fn it_can_be_ended_when_the_terminal_stops_reading() {
    // All at once, as each of them has to be waited for.
    let mut stuck: Vec<Terminal> = (0..4)
        .map(|_| Terminal::open(&["-a", "-i", "100"]))
        .collect();
    let mut command = Command::new(WUT);
    command.args(["-a", "-i", "100"]);
    let mut owner = Terminal::start(command, Owner::Wut);
    for t in stuck.iter_mut().chain([&mut owner]) {
        t.wait_for("Most memory");
        t.stall();
    }
    std::thread::sleep(Duration::from_millis(500)); // for a frame that has to wait
    for (t, signal) in stuck
        .iter()
        .zip([libc::SIGTERM, libc::SIGINT, libc::SIGHUP])
    {
        t.signal(signal);
    }
    stuck[3].press("\x03"); // ctrl-c, which is a key here
    owner.signal(libc::SIGTERM);
    // It takes three seconds, and one more where there is no way to leave the screen. Asking
    // again does not put it off, or the first would be gone after five and a half.
    let asked = Instant::now();
    std::thread::sleep(Duration::from_millis(2500));
    stuck[0].signal(libc::SIGTERM);
    for t in &mut stuck {
        t.status_by(asked + Duration::from_secs(5)); // before anybody reads again
    }
    let status = owner.status_by(asked + Duration::from_secs(6));
    assert!(status.success(), "{status}");
    for t in stuck {
        *t.read.lock().unwrap() = true;
        t.gives_the_terminal_back();
    }
}

#[test]
fn it_leaves_the_screen_when_it_was_only_held_up() {
    // By the time it goes on, its three seconds are over. Nothing keeps the terminal.
    let mut command = Command::new(WUT);
    command.args(["-a", "-i", "10000"]);
    let mut t = Terminal::start(command, Owner::Wut);
    t.wait_for("Most memory");
    std::thread::sleep(Duration::from_secs(1)); // both early samples are in, and it waits
    t.signal(libc::SIGTERM);
    // Long enough for that to arrive, but mostly not to act on it: that can take half a second.
    std::thread::sleep(Duration::from_millis(30));
    t.signal(libc::SIGSTOP);
    std::thread::sleep(Duration::from_millis(3500));
    t.signal(libc::SIGCONT);
    t.wait_for(SHOW_CURSOR);
    let status = t.status();
    assert!(status.success(), "{status}");
}

/// wut under a shell that can stop and resume it, and says its pid. That is dash: bash, which
/// is `/bin/sh` on macOS, does not hand over the terminal unless somebody types into it.
/// Not every Linux has dash; there is nothing to test without it.
fn open_as_job(then: &str) -> Option<Terminal> {
    const DASH: &str = "/bin/dash";
    if !std::path::Path::new(DASH).exists() {
        eprintln!("not tested: there is no {DASH} here to stop and resume wut");
        return None;
    }
    const JOB: &str = r#"set -m; sh -c 'echo $$ >&2; exec "$0" -a -i 100 2>&1' "$0"; "#;
    let script = format!("{JOB} {then}; echo $? >&2");
    Some(Terminal::open_in_shell(DASH, &script))
}

#[test]
fn time_spent_suspended_does_not_count() {
    let Some(mut t) = open_as_job("sleep 4; fg >/dev/null") else {
        return;
    };
    let said = t.said();
    t.wait_for("Most memory");
    t.press("\x1a\x03"); // ctrl-z, and ctrl-c before it has stopped
    let long = Duration::from_secs(15);
    assert!(said.recv_timeout(long).is_ok());
    assert_eq!(said.recv_timeout(long).as_deref(), Ok("0"));
    while let Ok(bytes) = t.screen.recv_timeout(Duration::from_millis(200)) {
        t.seen.push_str(&String::from_utf8_lossy(&bytes));
    }
    // It comes back and leaves again, instead of only the latter on the shell's screen.
    let order: Vec<&str> = t
        .seen
        .split("\x1b[?1049")
        .skip(1)
        .map(|s| &s[..1])
        .collect();
    assert_eq!(order, ["l", "h", "l"], "{ENTER:?} is h");
}

#[test]
fn it_can_be_ended_in_the_background() {
    // Stopped by somebody else, so that it did not leave the screen, and then resumed there.
    let Some(mut t) = open_as_job("bg >/dev/null; wait %1") else {
        return;
    };
    let said = t.said();
    let long = Duration::from_secs(15);
    let pid: i32 = said.recv_timeout(long).unwrap().parse().unwrap();
    t.wait_for("Most memory");
    // SAFETY: takes plain integers.
    let signal = |signal| unsafe { libc::kill(pid, signal) };
    signal(libc::SIGSTOP);
    std::thread::sleep(Duration::from_secs(1));
    t.stall();
    std::thread::sleep(Duration::from_millis(500)); // for a frame that has to wait
    signal(libc::SIGTERM);
    // It must not touch a terminal that is somebody else's: that would stop it.
    assert_eq!(said.recv_timeout(long).as_deref(), Ok("0"));
}

/// What only Linux can show.
#[cfg(target_os = "linux")]
#[test]
fn it_can_be_ended_when_the_terminal_is_stopped() {
    let mut t = Terminal::open(&["-a", "-i", "100"]);
    t.wait_for("Most memory");

    // Only the main thread takes the alarm that is about to come.
    let tasks = std::fs::read_dir(format!("/proc/{}/task", t.child.id())).unwrap();
    let mut takers = Vec::new();
    for task in tasks {
        let task = task.unwrap();
        let status = std::fs::read_to_string(task.path().join("status")).unwrap();
        let blocked = status.lines().find_map(|l| l.strip_prefix("SigBlk:"));
        let blocked = u64::from_str_radix(blocked.unwrap().trim(), 16).unwrap();
        if blocked & (1 << (libc::SIGALRM - 1)) == 0 {
            takers.push(task.file_name().into_string().unwrap());
        }
    }
    assert_eq!(takers, [t.child.id().to_string()]);

    // As with scroll lock on a console: not even the end of it can be written.
    // SAFETY: takes plain integers.
    assert_eq!(unsafe { libc::tcflow(t.user.as_raw_fd(), libc::TCOOFF) }, 0);
    std::thread::sleep(Duration::from_millis(500)); // for a frame that has to wait
    t.signal(libc::SIGTERM);
    let status = t.status_by(Instant::now() + Duration::from_secs(7));
    assert!(status.success(), "{status}");
    assert_eq!(settings(&t.user).c_lflag, t.before.c_lflag);
}

#[test]
fn a_closed_terminal_ends_it_like_a_key_does() {
    // It finds out from a frame that cannot be drawn.
    let mut t = Terminal::open(&["-a", "-i", "100"]);
    t.wait_for("Most memory");
    t.close();
    let status = t.status();
    assert!(status.success(), "{status}");

    // Or, when the next frame is far away, from a signal. The system sends that to
    // those whose controlling terminal it was, which this one is not.
    let mut t = Terminal::open(&["-a", "-i", "10000"]);
    t.wait_for("Most memory");
    t.close();
    // SAFETY: takes plain integers.
    unsafe { libc::kill(t.child.id() as i32, libc::SIGHUP) };
    let status = t.status();
    assert!(status.success(), "{status}");
}

#[test]
fn it_ends_well_when_the_shell_goes_first() {
    // How wut ended is said by a second shell, which outlives the hangup.
    let script = "(trap '' HUP; \"$0\" -a -i 100 2>&1; echo $? >&2); :";
    let mut t = Terminal::open_in_shell("/bin/sh", script);
    t.wait_for("Most memory");
    // On macOS this alone takes the terminal away, and with other errors than closing it.
    t.child.kill().unwrap();
    std::thread::sleep(Duration::from_millis(500));
    t.close();
    let status = t.said().recv_timeout(Duration::from_secs(10));
    // SAFETY: takes plain integers. The shell has not been waited for, so the group is ours.
    unsafe { libc::kill(-(t.child.id() as i32), libc::SIGKILL) };
    assert_eq!(status.as_deref(), Ok("0"));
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
