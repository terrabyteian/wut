//! Memory and CPU time of processes that libproc will not discuss.
//!
//! Without root, `proc_pid_rusage` refuses every process owned by someone else.
//! The kernel also keeps a *ledger* per process, an account of what it uses, and
//! lets anybody read those. Its `phys_footprint` is the very number that
//! `proc_pid_rusage`, Activity Monitor and `top` report.
//!
//! The call is exported by libSystem but not in the public SDK, so it is looked
//! up at run time. Entries move between versions of macOS and are found by name.

use std::ffi::{c_int, c_void};
use std::io;

type LedgerFn = unsafe extern "C" fn(c_int, *mut c_void, *mut c_void, *mut c_void) -> c_int;

const ENTRY_INFO: c_int = 1;
const TEMPLATE_INFO: c_int = 2;
/// There were 70 kinds of entries when this was written.
const KINDS: usize = 256;
/// The two we want are among the first of them.
const READ: usize = 32;

/// `struct ledger_template_info`
#[repr(C)]
#[derive(Clone, Copy)]
struct Kind {
    name: [u8; 32],
    group: [u8; 32],
    units: [u8; 32],
}

/// `struct ledger_entry_info`
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Entry {
    balance: i64,
    credit: i64,
    debit: i64,
    limit: u64,
    refill_period: u64,
    last_refill: u64,
}

pub struct Ledgers {
    read: LedgerFn,
    memory: usize,
    cpu: usize,
}

impl Ledgers {
    /// `None` if this macOS does not have them, or not the entries we need.
    pub fn open() -> Option<Self> {
        let none = std::ptr::null_mut();
        let mut kinds = vec![
            Kind {
                name: [0; 32],
                group: [0; 32],
                units: [0; 32],
            };
            KINDS
        ];
        let mut count = KINDS as c_int;
        // SAFETY: the symbol, when present, has this signature, and `count` says
        // how many records there is room for.
        let (read, rc) = unsafe {
            let f = libc::dlsym(libc::RTLD_DEFAULT, c"ledger".as_ptr());
            if f.is_null() {
                return None;
            }
            let read = std::mem::transmute::<*mut c_void, LedgerFn>(f);
            let room = (&raw mut count).cast();
            (
                read,
                read(TEMPLATE_INFO, kinds.as_mut_ptr().cast(), room, none),
            )
        };
        if rc != 0 {
            return None;
        }
        kinds.truncate(count.max(0) as usize);
        let find = |name: &[u8]| {
            let is = |k: &Kind| k.name.starts_with(name) && k.name.get(name.len()) == Some(&0);
            kinds.iter().position(is).filter(|i| *i < READ)
        };
        Some(Ledgers {
            read,
            memory: find(b"phys_footprint")?,
            cpu: find(b"cpu_time")?,
        })
    }

    /// The first entries of a process, and how many there are.
    fn entries(&self, pid: i32) -> io::Result<([Entry; READ], usize)> {
        let mut entries = [Entry::default(); READ];
        let mut count = READ as c_int;
        // SAFETY: the pid is passed by value in place of the first pointer, and
        // `count` says how many records there is room for.
        let rc = unsafe {
            (self.read)(
                ENTRY_INFO,
                pid as usize as *mut c_void,
                entries.as_mut_ptr().cast(),
                (&raw mut count).cast(),
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((entries, count as usize))
    }

    /// Whether the kernel says that there is no such process. It says so of a zombie
    /// too, which is still listed, and of one that is about to be a zombie.
    pub fn has_no(&self, pid: i32) -> bool {
        let error = self.entries(pid).err().and_then(|e| e.raw_os_error());
        error == Some(libc::ESRCH)
    }

    /// CPU time in Mach units, and physical footprint in bytes.
    pub fn of(&self, pid: i32) -> Option<(u64, u64)> {
        let (entries, count) = self.entries(pid).ok()?;
        if count <= self.memory.max(self.cpu) {
            return None;
        }
        let cpu = entries[self.cpu].credit;
        Some((
            cpu.try_into().ok()?,
            entries[self.memory].balance.max(0) as u64,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_can_be_read_and_nobody_is_not_zero() {
        let ledgers = Ledgers::open().expect("this macOS has ledgers");
        // The kernel and launchd, which libproc keeps from everybody but root.
        for pid in [0, 1] {
            let (cpu, memory) = ledgers.of(pid).unwrap();
            assert!(cpu > 0 && memory > 0, "{pid}: {cpu}, {memory}");
        }
        assert!(ledgers.of(i32::MAX).is_none());
    }

    #[test]
    fn a_zombie_has_no_account_though_it_is_still_listed() {
        let ledgers = Ledgers::open().unwrap();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !ledgers.has_no(pid) {
            assert!(std::time::Instant::now() < end, "it never ended");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(super::super::started(pid).is_some(), "still listed");
        child.wait().unwrap();
        assert!(!ledgers.has_no(1) && !ledgers.has_no(std::process::id() as i32));
    }

    /// `874M`, `1399M+`, `4336K-` → bytes, and the size of one unit.
    fn size(text: &str) -> Option<(f64, f64)> {
        let text = text.trim_end_matches(['+', '-']);
        let (number, unit) = text.split_at_checked(text.len().checked_sub(1)?)?;
        let unit = 1024f64.powi("BKMG".find(unit)? as i32);
        Some((number.parse::<f64>().ok()? * unit, unit))
    }

    /// `top` may ask the kernel about everybody the official way. What we show has
    /// to be the same, on whichever macOS this runs.
    #[test]
    fn memory_is_what_top_says() {
        let ledgers = Ledgers::open().unwrap();
        let top = std::process::Command::new("/usr/bin/top")
            .args(["-l", "1", "-F", "-R", "-o", "pid", "-stats", "pid,mem"])
            .env("LC_ALL", "C")
            .output()
            .unwrap();
        let (mut all, mut wrong) = (0, Vec::new());
        for line in String::from_utf8_lossy(&top.stdout).lines() {
            let words: Vec<&str> = line.split_whitespace().collect();
            let [pid, memory] = words[..] else { continue };
            let (Ok(pid), Some((theirs, unit))) = (pid.parse(), size(memory)) else {
                continue;
            };
            let Some((_, ours)) = ledgers.of(pid) else {
                continue; // it has exited
            };
            all += 1;
            // Rounded, and some have moved on in the meantime.
            if (ours as f64 - theirs).abs() > unit + theirs * 0.05 {
                wrong.push((pid, memory.to_string(), ours, theirs));
            }
        }
        assert!(all > 50, "only {all} processes to compare");
        assert!(
            wrong.len() * 10 < all,
            "{} of {all}: {wrong:?}",
            wrong.len()
        );
        // In a virtual machine the kernel has a hundred KB or two to its name, and a
        // few pages of 16 KB that come or go in the meantime are most of that.
        const PAGES: f64 = 512.0 * 1024.0;
        let kernel = |w: &&(i32, String, u64, f64)| w.0 == 0 && (w.2 as f64 - w.3).abs() > PAGES;
        assert!(wrong.iter().find(kernel).is_none(), "the kernel: {wrong:?}");
    }
}
