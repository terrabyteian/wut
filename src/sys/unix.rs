//! What macOS and Linux do the same way.

use std::ffi::{c_int, CStr};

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
