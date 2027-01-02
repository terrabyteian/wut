//! What macOS and Linux do the same way.

use std::ffi::{c_int, CStr, CString};

use super::{started, ProcKey};

pub fn is_root() -> bool {
    // SAFETY: no preconditions.
    unsafe { libc::geteuid() == 0 }
}

pub fn load() -> [f64; 3] {
    let mut load = [0.0; 3];
    // SAFETY: room for the three values requested.
    unsafe { libc::getloadavg(load.as_mut_ptr(), 3) };
    load
}

pub fn user_name(uid: u32) -> String {
    // SAFETY: only the collector thread calls getpwuid, and the name is copied
    // before anything else can overwrite the static buffer.
    unsafe {
        let pw = libc::getpwuid(uid);
        if pw.is_null() {
            uid.to_string()
        } else {
            CStr::from_ptr((*pw).pw_name).to_string_lossy().into_owned()
        }
    }
}

/// A network interface, as far as macOS and Linux describe it the same way.
#[derive(PartialEq, Debug)]
pub struct Interface {
    pub name: String,
    pub running: bool,
    /// The first IPv4 address, or else the first of IPv6.
    pub address: Option<String>,
}

/// In the order that the system lists them.
pub fn interfaces() -> Vec<Interface> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let mut out: Vec<(Interface, Option<String>)> = Vec::new();
    let mut first = std::ptr::null_mut();
    // SAFETY: a plain out-parameter. The list is walked before it is freed, and each
    // address is read as the kind that it says it is.
    unsafe {
        if libc::getifaddrs(&mut first) != 0 {
            return Vec::new();
        }
        let mut next = first;
        while let Some(i) = next.as_ref() {
            next = i.ifa_next;
            if i.ifa_addr.is_null() {
                continue;
            }
            let name = CStr::from_ptr(i.ifa_name).to_string_lossy();
            let at = out.iter().position(|(o, _)| o.name == name);
            let at = at.unwrap_or_else(|| {
                let interface = Interface {
                    name: name.into_owned(),
                    running: i.ifa_flags as c_int & libc::IFF_RUNNING != 0,
                    address: None,
                };
                out.push((interface, None));
                out.len() - 1
            });
            let (interface, v6) = &mut out[at];
            match c_int::from((*i.ifa_addr).sa_family) {
                libc::AF_INET if interface.address.is_none() => {
                    let a = i.ifa_addr.cast::<libc::sockaddr_in>().read_unaligned();
                    let a = Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr));
                    interface.address = Some(a.to_string());
                }
                libc::AF_INET6 if v6.is_none() => {
                    let a = i.ifa_addr.cast::<libc::sockaddr_in6>().read_unaligned();
                    *v6 = Some(Ipv6Addr::from(a.sin6_addr.s6_addr).to_string());
                }
                _ => {}
            }
        }
        libc::freeifaddrs(first);
    }
    let whole = |(mut i, v6): (Interface, _)| {
        i.address = i.address.or(v6);
        i
    };
    out.into_iter().map(whole).collect()
}

/// CPU time used by this process.
pub fn own_cpu_ns() -> u64 {
    // SAFETY: zeroed is valid for rusage and the pointer is to a local.
    let r = unsafe {
        let mut r: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut r);
        r
    };
    [r.ru_utime, r.ru_stime]
        .iter()
        .map(|t| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1000)
        .sum()
}

/// Signals a process only if the pid still belongs to the process that was on screen.
pub fn signal(key: ProcKey, signal: c_int) -> Result<(), String> {
    if key.pid <= 1 {
        return Err("refusing to signal the system".into());
    }
    if started(key.pid) != Some(key.start_us) {
        return Err("already gone".into());
    }
    // SAFETY: takes plain integers.
    if unsafe { libc::kill(key.pid, signal) } != 0 {
        return Err(why_not(&std::io::Error::last_os_error()));
    }
    Ok(())
}

/// Every signal that has a name, by number. Linux has more, without names.
pub fn signals() -> &'static [(c_int, &'static str)] {
    macro_rules! named {
        ($($name:ident)*) => { &[$((libc::$name, stringify!($name))),*] };
    }
    #[cfg(target_os = "linux")]
    return named!(
        SIGHUP SIGINT SIGQUIT SIGILL SIGTRAP SIGABRT SIGBUS SIGFPE SIGKILL SIGUSR1
        SIGSEGV SIGUSR2 SIGPIPE SIGALRM SIGTERM SIGCHLD SIGCONT SIGSTOP SIGTSTP SIGTTIN
        SIGTTOU SIGURG SIGXCPU SIGXFSZ SIGVTALRM SIGPROF SIGWINCH SIGIO SIGPWR SIGSYS
    );
    #[cfg(target_os = "macos")]
    return named!(
        SIGHUP SIGINT SIGQUIT SIGILL SIGTRAP SIGABRT SIGEMT SIGFPE SIGKILL SIGBUS
        SIGSEGV SIGSYS SIGPIPE SIGALRM SIGTERM SIGURG SIGSTOP SIGTSTP SIGCONT SIGCHLD
        SIGTTIN SIGTTOU SIGIO SIGXCPU SIGXFSZ SIGVTALRM SIGPROF SIGWINCH SIGINFO SIGUSR1
        SIGUSR2
    );
}

/// Changes how much a process yields to others, under the same condition as `signal`.
pub fn renice(key: ProcKey, nice: c_int) -> Result<(), String> {
    if key.pid <= 1 {
        return Err("refusing to change the system".into());
    }
    if started(key.pid) != Some(key.start_us) {
        return Err("already gone".into());
    }
    // SAFETY: takes plain integers.
    if unsafe { libc::setpriority(libc::PRIO_PROCESS as _, key.pid as _, nice) } != 0 {
        let e = std::io::Error::last_os_error();
        // A lower value than it has, and not "that is somebody else's".
        return Err(match e.raw_os_error() {
            Some(libc::EACCES) => "only root can make it yield less".into(),
            _ => why_not(&e),
        });
    }
    Ok(())
}

/// The time of day, written as `strftime` would.
pub fn clock_text(format: &str) -> String {
    let Ok(format) = CString::new(format) else {
        return String::new();
    };
    let mut text = [0u8; 128];
    // SAFETY: zeroed is valid for tm, the pointers are to locals, and the buffer has the
    // size that is passed along. A text that does not fit has length 0.
    let n = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut parts: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut parts);
        let to = text.as_mut_ptr().cast();
        libc::strftime(to, text.len(), format.as_ptr(), &parts)
    };
    String::from_utf8_lossy(&text[..n]).into_owned()
}

pub fn host_name() -> String {
    let mut name = [0u8; 256];
    // SAFETY: one byte less than there is, so that the last one stays 0.
    unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) };
    let end = name.iter().position(|&b| b == 0).unwrap_or(0);
    String::from_utf8_lossy(&name[..end]).into_owned()
}

/// Who runs wut. Not by asking for the name of our own user id, which only the
/// collector may do: see `user_name`.
pub fn login() -> String {
    std::env::var("USER").unwrap_or_default()
}

/// An extended regular expression of POSIX.
pub struct Pattern(libc::regex_t);

impl Pattern {
    /// Nothing if it makes no sense, as while it is still being typed.
    pub fn new(text: &str) -> Option<Self> {
        let text = CString::new(text).ok()?;
        let mut compiled = std::mem::MaybeUninit::<libc::regex_t>::zeroed();
        // SAFETY: a NUL-terminated text, and room for the result, which is only used if
        // there is one.
        unsafe {
            let flags = libc::REG_EXTENDED | libc::REG_NOSUB;
            let rc = libc::regcomp(compiled.as_mut_ptr(), text.as_ptr(), flags);
            (rc == 0).then(|| Pattern(compiled.assume_init()))
        }
    }

    pub fn finds(&self, text: &str) -> bool {
        let Ok(text) = CString::new(text) else {
            return false;
        };
        // SAFETY: it is compiled, and with no room for matches none are written.
        unsafe { libc::regexec(&self.0, text.as_ptr(), 0, std::ptr::null_mut(), 0) == 0 }
    }
}

impl Drop for Pattern {
    fn drop(&mut self) {
        // SAFETY: compiled by `new`, and only freed here.
        unsafe { libc::regfree(&mut self.0) };
    }
}

/// What an error of `kill` means.
fn why_not(e: &std::io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::EPERM) => "not permitted, try sudo wut".into(),
        Some(libc::ESRCH) => "already gone".into(),
        _ => e.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Sleeper;
    use super::*;

    #[test]
    fn a_pattern_finds_what_it_describes_or_is_none() {
        let p = Pattern::new("^fire(fox|wall)[0-9]+$").unwrap();
        assert!(p.finds("firefox12") && p.finds("firewall1"));
        assert!(!p.finds("firefox") && !p.finds("a firefox12"));
        assert!(!p.finds("firefox1\0"));
        for incomplete in ["(", "[a", "a\0b"] {
            assert!(Pattern::new(incomplete).is_none(), "{incomplete:?}");
        }
    }

    #[test]
    fn the_time_is_written_as_asked() {
        let time = clock_text("at %H:%M");
        assert_eq!(time.len(), 8, "{time}");
        assert!(time.starts_with("at ") && &time[5..6] == ":");
        assert_eq!(clock_text(""), "");
        assert_eq!(clock_text("a\0b"), "");
        assert_eq!(clock_text(&"%A".repeat(200)), "", "too long");
    }

    #[test]
    fn only_the_process_that_was_meant_is_signalled() {
        let (mut child, key) = Sleeper::start();
        // The pid now belongs to somebody who started at another time.
        for start_us in [key.start_us - 1, key.start_us + 1] {
            let other = ProcKey { start_us, ..key };
            assert_eq!(signal(other, libc::SIGKILL), Err("already gone".into()));
        }
        assert!(child.runs());
        drop(child);
        assert_eq!(signal(key, libc::SIGTERM), Err("already gone".into()));
    }

    #[test]
    fn the_signal_that_arrives_is_the_one_that_was_sent() {
        for sent in [libc::SIGTERM, libc::SIGKILL] {
            let (mut child, key) = Sleeper::start();
            assert_eq!(signal(key, sent), Ok(()));
            assert_eq!(child.ended_by(), Some(sent));
        }
    }

    /// No system has a signal with this number, so the call fails for root as well, and
    /// the process is this test's own. Others that `kill` fails for are not: hence the
    /// second half.
    #[test]
    fn a_signal_that_could_not_be_sent_is_a_failure() {
        let (mut child, key) = Sleeper::start();
        let error = std::io::Error::from_raw_os_error;
        assert_eq!(signal(key, 9999), Err(error(libc::EINVAL).to_string()));
        assert!(child.runs());

        assert_eq!(why_not(&error(libc::EPERM)), "not permitted, try sudo wut");
        assert_eq!(why_not(&error(libc::ESRCH)), "already gone");
    }

    #[test]
    fn only_the_process_that_was_meant_is_made_to_yield() {
        let (mut child, key) = Sleeper::start();
        let other = ProcKey {
            start_us: key.start_us + 1,
            ..key
        };
        assert_eq!(renice(other, 19), Err("already gone".into()));
        assert!(renice(ProcKey { pid: 1, ..key }, 19).is_err());
        assert_eq!(renice(key, 19), Ok(()));
        // SAFETY: takes plain integers.
        let now = unsafe { libc::getpriority(libc::PRIO_PROCESS as _, key.pid as _) };
        assert_eq!(now, 19);
        if !is_root() {
            let why = renice(key, 5).unwrap_err();
            assert!(why.contains("root"), "{why}");
        }
        assert!(child.runs());
    }

    #[test]
    fn the_loopback_interface_has_its_address() {
        let all = interfaces();
        let of = |name: &str| all.iter().find(|i| i.name == name);
        let lo = of("lo").or_else(|| of("lo0")).unwrap();
        assert!(lo.running);
        assert_eq!(lo.address.as_deref(), Some("127.0.0.1"));
        let mut names: Vec<_> = all.iter().map(|i| &i.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), all.len(), "each is listed once");
    }

    /// To `kill`, 0 and below mean whole groups of processes.
    #[test]
    fn the_system_is_never_signalled() {
        for pid in [1, 0, -1, i32::MIN] {
            // Whether or not it is the one that was on screen. 0 only asks whether it
            // could be signalled, should this ever get through.
            for start_us in [started(pid.max(0)).unwrap_or(0), 7] {
                let why = signal(ProcKey { pid, start_us }, 0).unwrap_err();
                assert!(why.contains("refusing"), "{pid}: {why}");
            }
        }
    }

    #[test]
    fn users_have_names_or_at_least_numbers() {
        assert_eq!(user_name(0), "root");
        assert_eq!(user_name(3_999_999_999), "3999999999");
    }
}
