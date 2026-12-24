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
        let e = std::io::Error::last_os_error();
        return Err(match e.raw_os_error() {
            Some(libc::EPERM) => "not permitted, try sudo wut".into(),
            Some(libc::ESRCH) => "already gone".into(),
            _ => e.to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn only_the_process_that_was_meant_is_signalled() {
        let mut child = Command::new("/bin/sleep").arg("60").spawn().unwrap();
        let pid = child.id() as i32;
        let start_us = started(pid).unwrap();
        // The pid now belongs to somebody who started later.
        let before = ProcKey {
            pid,
            start_us: start_us - 1,
        };
        assert_eq!(signal(before, libc::SIGKILL), Err("already gone".into()));
        assert!(child.try_wait().unwrap().is_none(), "it still runs");
        assert_eq!(signal(ProcKey { pid, start_us }, libc::SIGTERM), Ok(()));
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert!(signal(ProcKey { pid, start_us }, libc::SIGTERM).is_err());
    }

    /// To `kill`, 0 and below mean whole groups of processes.
    #[test]
    fn the_system_is_never_signalled() {
        for pid in [1, 0, -1, i32::MIN] {
            let start_us = started(pid.max(0)).unwrap_or(0);
            let why = signal(ProcKey { pid, start_us }, 0).unwrap_err();
            assert!(why.contains("refusing"), "{pid}: {why}");
        }
    }

    #[test]
    fn users_have_names_or_at_least_numbers() {
        assert_eq!(user_name(0), "root");
        assert_eq!(user_name(3_999_999_999), "3999999999");
    }
}
