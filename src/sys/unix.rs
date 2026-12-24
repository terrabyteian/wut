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

/// CPU time used by this process and the helpers it has waited for.
pub fn own_cpu_ns() -> u64 {
    [libc::RUSAGE_SELF, libc::RUSAGE_CHILDREN]
        .into_iter()
        .map(|who| {
            // SAFETY: zeroed is valid for rusage and the pointer is to a local.
            let r = unsafe {
                let mut r: libc::rusage = std::mem::zeroed();
                libc::getrusage(who, &mut r);
                r
            };
            [r.ru_utime, r.ru_stime]
                .iter()
                .map(|t| t.tv_sec as u64 * 1_000_000_000 + t.tv_usec as u64 * 1000)
                .sum::<u64>()
        })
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
