//! Resource totals per *coalition*: a launchd service together with every
//! process it started, or an app with its helpers.
//!
//! The kernel tells anyone these totals, including those of system services
//! whose processes it refuses to discuss one by one. They are the same
//! counters `ps` and `top` are fed from, at a few microseconds per read, and
//! they keep counting for members that have already exited.
//!
//! The interface is exported by libSystem but not in the public SDK, so it is
//! looked up at run time and everything here degrades to `None`.

use std::ffi::{c_int, c_void};

use super::Flow;

type InfoFn = unsafe extern "C" fn(u64, *mut c_void, usize) -> c_int;

const PROC_PIDCOALITIONINFO: c_int = 20;

/// Leading fields of `struct coalition_resource_usage`, in 64-bit words.
const CPU_TIME: usize = 3;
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

    /// CPU time in Mach units and bytes of disk I/O since the coalition began.
    pub fn usage(&self, id: u64) -> Option<(u64, Flow)> {
        let mut words = [0u64; 64];
        // SAFETY: the kernel writes at most the size we pass.
        let rc = unsafe { self.info?(id, words.as_mut_ptr().cast(), size_of_val(&words)) };
        (rc == 0).then(|| {
            let disk = Flow {
                read: words[BYTES_READ],
                written: words[BYTES_WRITTEN],
            };
            (words[CPU_TIME], disk)
        })
    }
}
