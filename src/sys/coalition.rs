//! Disk use per *coalition*: a launchd service together with every process it
//! started, or an app with its helpers.
//!
//! The kernel tells anyone these totals, including those of system services
//! whose processes it refuses to discuss one by one. They keep counting for
//! members that have already exited. (CPU and memory come from `ledger`.)
//!
//! The interface is exported by libSystem but not in the public SDK, so it is
//! looked up at run time and everything here degrades to `None`.

use std::ffi::{c_int, c_void};

use super::Flow;

type InfoFn = unsafe extern "C" fn(u64, *mut c_void, usize) -> c_int;

const PROC_PIDCOALITIONINFO: c_int = 20;

/// Leading fields of `struct coalition_resource_usage`, in 64-bit words.
const BYTES_READ: usize = 6;
const BYTES_WRITTEN: usize = 7;

pub struct Coalitions {
    info: Option<InfoFn>,
}

impl Coalitions {
    pub fn new() -> Self {
        // SAFETY: the symbol, when present, has this signature.
        let info = unsafe {
            let f = libc::dlsym(
                libc::RTLD_DEFAULT,
                c"coalition_info_resource_usage".as_ptr(),
            );
            (!f.is_null()).then(|| std::mem::transmute::<*mut c_void, InfoFn>(f))
        };
        Coalitions { info }
    }

    /// The resource coalition a process belongs to; fixed for its lifetime.
    pub fn of(&self, pid: i32) -> Option<u64> {
        self.info?;
        // struct proc_pidcoalitioninfo { u64 coalition_id[2]; u64 reserved[3]; }
        let mut ids = [0u64; 5];
        let size = size_of_val(&ids) as c_int;
        // SAFETY: the buffer has the size we pass.
        let n = unsafe {
            libc::proc_pidinfo(pid, PROC_PIDCOALITIONINFO, 0, ids.as_mut_ptr().cast(), size)
        };
        (n > 0 && ids[0] != 0).then_some(ids[0])
    }

    /// Bytes of disk I/O since the coalition began.
    pub fn disk(&self, id: u64) -> Option<Flow> {
        let mut words = [0u64; 64];
        // SAFETY: the kernel writes at most the size we pass.
        let rc = unsafe { self.info?(id, words.as_mut_ptr().cast(), size_of_val(&words)) };
        (rc == 0).then(|| transferred(&words))
    }
}

fn transferred(words: &[u64; 64]) -> Flow {
    Flow {
        read: words[BYTES_READ],
        written: words[BYTES_WRITTEN],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_use_is_found_among_the_other_figures_of_a_coalition() {
        // As in `struct coalition_resource_usage` of the XNU sources
        // (osfmk/mach/coalition.h). No SDK has it.
        let fields = [
            ("tasks_started", 11),
            ("tasks_exited", 12),
            ("time_nonempty", 13),
            ("cpu_time", 14),
            ("interrupt_wakeups", 15),
            ("platform_idle_wakeups", 16),
            ("bytesread", 5000),
            ("byteswritten", 300),
            ("gpu_time", 17),
            ("cpu_time_billed_to_me", 18),
            ("cpu_time_billed_to_others", 19),
            ("energy", 20),
            ("logical_immediate_writes", 400),
        ];
        let mut words = [0; 64];
        for (word, (_, value)) in words.iter_mut().zip(fields) {
            *word = value;
        }
        let (read, written) = (5000, 300);
        assert_eq!(transferred(&words), Flow { read, written });
    }
}
