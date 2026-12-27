//! The few IORegistry values wut needs: drive counters, GPU load and who causes it,
//! core kinds.

use std::ffi::{c_char, c_void, CStr, CString};

use super::{Flow, Gpu};
use crate::fast::Map;

type CFTypeRef = *const c_void;
type IoObject = u32;

const KERN_SUCCESS: i32 = 0;
const CF_NUMBER_SINT64: isize = 4;
const CF_UTF8: u32 = 0x0800_0100;
const SEARCH_PARENTS: u32 = 1 | 2; // kIORegistryIterateRecursively | kIORegistryIterateParents

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFArrayGetCount(a: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(a: CFTypeRef, i: isize) -> CFTypeRef;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(n: CFTypeRef, kind: isize, out: *mut c_void) -> u8;
    fn CFStringCreateWithCString(a: CFTypeRef, s: *const c_char, enc: u32) -> CFTypeRef;
    fn CFStringGetCString(s: CFTypeRef, buf: *mut c_char, len: isize, enc: u32) -> u8;
    fn CFDataGetBytePtr(d: CFTypeRef) -> *const u8;
    fn CFDataGetLength(d: CFTypeRef) -> isize;
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(port: u32, matching: *mut c_void, it: *mut IoObject) -> i32;
    fn IOIteratorNext(it: IoObject) -> IoObject;
    fn IOIteratorIsValid(it: IoObject) -> u32;
    fn IORegistryEntryGetRegistryEntryID(e: IoObject, id: *mut u64) -> i32;
    fn IOObjectRelease(o: IoObject) -> i32;
    fn IORegistryEntryCreateCFProperty(
        e: IoObject,
        key: CFTypeRef,
        a: CFTypeRef,
        o: u32,
    ) -> CFTypeRef;
    fn IORegistryEntrySearchCFProperty(
        e: IoObject,
        plane: *const c_char,
        key: CFTypeRef,
        a: CFTypeRef,
        o: u32,
    ) -> CFTypeRef;
    fn IORegistryEntryFromPath(port: u32, path: *const c_char) -> IoObject;
    fn IORegistryEntryGetChildIterator(e: IoObject, plane: *const c_char, it: *mut IoObject)
        -> i32;
}

/// An owned CoreFoundation reference.
struct Cf(CFTypeRef);

impl Cf {
    fn own(r: CFTypeRef) -> Option<Cf> {
        // Not `then_some`: that would build, and drop, a `Cf` around null.
        (!r.is_null()).then(|| Cf(r))
    }
    fn string(s: &str) -> Option<Cf> {
        let c = CString::new(s).ok()?;
        // SAFETY: `c` is NUL-terminated and outlives the call, which copies it.
        Cf::own(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), CF_UTF8) })
    }
    /// A value inside a dictionary, passed to `read` while the dictionary is alive.
    fn get<T>(&self, key: &str, read: impl Fn(CFTypeRef) -> Option<T>) -> Option<T> {
        value(self.0, &Cf::string(key)?, read)
    }
    fn number(&self, key: &str) -> Option<u64> {
        self.get(key, as_u64)
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: constructed only from +1 references.
        unsafe { CFRelease(self.0) }
    }
}

/// Looks up `key` if `dict` is a dictionary.
fn value<T>(dict: CFTypeRef, key: &Cf, read: impl Fn(CFTypeRef) -> Option<T>) -> Option<T> {
    // SAFETY: the type is checked before use; the borrowed value cannot outlive
    // the dictionary because `read` returns an owned `T`.
    unsafe {
        if CFGetTypeID(dict) != CFDictionaryGetTypeID() {
            return None;
        }
        let v = CFDictionaryGetValue(dict, key.0);
        if v.is_null() {
            None
        } else {
            read(v)
        }
    }
}

/// The sum of a number that every dictionary in a list has.
fn sum(list: &Cf, key: &Cf) -> Option<u64> {
    // SAFETY: the type is checked first, and each item is borrowed from `list`
    // only while that is alive.
    unsafe {
        if CFGetTypeID(list.0) != CFArrayGetTypeID() {
            return None;
        }
        let items = (0..CFArrayGetCount(list.0)).map(|i| CFArrayGetValueAtIndex(list.0, i));
        Some(items.filter_map(|item| value(item, key, as_u64)).sum())
    }
}

fn as_u64(v: CFTypeRef) -> Option<u64> {
    let mut out = 0i64;
    // SAFETY: type checked; `out` matches the requested width.
    let ok = unsafe {
        CFGetTypeID(v) == CFNumberGetTypeID()
            && CFNumberGetValue(v, CF_NUMBER_SINT64, (&raw mut out).cast()) != 0
    };
    ok.then_some(out as u64)
}

fn as_text(v: CFTypeRef) -> Option<String> {
    // SAFETY: each branch checks the type first and stays within its length.
    unsafe {
        let kind = CFGetTypeID(v);
        if kind == CFStringGetTypeID() {
            let mut buf = [0 as c_char; 256];
            (CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, CF_UTF8) != 0)
                .then(|| CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned())
        } else if kind == CFDataGetTypeID() {
            let (start, len) = (CFDataGetBytePtr(v), CFDataGetLength(v));
            if start.is_null() || len <= 0 {
                return None;
            }
            let bytes = std::slice::from_raw_parts(start, len as usize);
            Some(
                String::from_utf8_lossy(bytes)
                    .trim_end_matches('\0')
                    .to_string(),
            )
        } else {
            None
        }
    }
}

/// An owned IOKit object.
struct Entry(IoObject);

impl Drop for Entry {
    fn drop(&mut self) {
        // SAFETY: we hold exactly one reference.
        unsafe {
            IOObjectRelease(self.0);
        }
    }
}

impl Entry {
    fn property(&self, key: &str) -> Option<Cf> {
        self.property_named(&Cf::string(key)?)
    }
    fn property_named(&self, key: &Cf) -> Option<Cf> {
        // SAFETY: valid entry and key; returns a +1 reference or null.
        Cf::own(unsafe { IORegistryEntryCreateCFProperty(self.0, key.0, std::ptr::null(), 0) })
    }
    fn inherited(&self, key: &str) -> Option<Cf> {
        let key = Cf::string(key)?;
        // SAFETY: as above.
        Cf::own(unsafe {
            IORegistryEntrySearchCFProperty(
                self.0,
                c"IOService".as_ptr(),
                key.0,
                std::ptr::null(),
                SEARCH_PARENTS,
            )
        })
    }
    /// Unlike a pid or a handle, never used again for something else.
    fn id(&self) -> Option<u64> {
        let mut id = 0;
        // SAFETY: a valid entry and a plain out-parameter.
        let rc = unsafe { IORegistryEntryGetRegistryEntryID(self.0, &mut id) };
        (rc == KERN_SUCCESS).then_some(id)
    }
    /// What is attached to it, or `None` if that changed while we were looking.
    fn children(&self, plane: &CStr) -> Option<Vec<Entry>> {
        let mut it = 0;
        // SAFETY: a valid entry, a NUL-terminated name and a plain out-parameter.
        let rc = unsafe { IORegistryEntryGetChildIterator(self.0, plane.as_ptr(), &mut it) };
        if rc != KERN_SUCCESS {
            return None;
        }
        let it = Entry(it);
        let all = drain(&it);
        // SAFETY: an iterator that is still ours. It ends early if the list changed.
        (unsafe { IOIteratorIsValid(it.0) } != 0).then_some(all)
    }
}

fn drain(it: &Entry) -> Vec<Entry> {
    // SAFETY: each returned object is a +1 reference, 0 ends the iteration.
    std::iter::from_fn(|| match unsafe { IOIteratorNext(it.0) } {
        0 => None,
        o => Some(Entry(o)),
    })
    .collect()
}

fn services(class: &CStr) -> Vec<Entry> {
    let mut it = 0;
    // SAFETY: IOServiceGetMatchingServices consumes the matching dictionary.
    let rc = unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(class.as_ptr()), &mut it) };
    if rc == KERN_SUCCESS {
        drain(&Entry(it))
    } else {
        Vec::new()
    }
}

/// Registry handles that are worth keeping between samples.
pub struct Registry {
    drives: Vec<Entry>,
    gpus: Vec<Entry>,
    /// By registry id.
    clients: Map<u64, Client>,
}

/// A connection to a GPU. The driver keeps an account of each, which anybody may read.
struct Client {
    /// `None` for what is not a connection of some process.
    pid: Option<i32>,
    /// Nanoseconds the GPU has worked for it, on the command queues it has now.
    worked: u64,
}

impl Client {
    /// Hands `add` what is new in its account. Returns whether it has one.
    fn settle(
        &mut self,
        account: impl FnOnce() -> Option<u64>,
        add: &mut impl FnMut(i32, u64),
    ) -> bool {
        let Some((pid, worked)) = self.pid.and_then(|pid| Some((pid, account()?))) else {
            return false;
        };
        // A queue that was closed takes its time with it. What the others did
        // meanwhile is lost then, rather than made up.
        let more = worked.saturating_sub(self.worked);
        self.worked = worked;
        if more > 0 {
            add(pid, more);
        }
        true
    }
}

/// From `pid 418, WindowServer`.
fn creator_pid(creator: &str) -> Option<i32> {
    creator
        .strip_prefix("pid ")?
        .split(',')
        .next()?
        .parse()
        .ok()
}

impl Registry {
    pub fn new() -> Self {
        let mut r = Registry {
            drives: Vec::new(),
            gpus: services(c"IOAccelerator"),
            clients: Map::default(),
        };
        r.rescan();
        r
    }

    /// Picks up drives that were plugged in or ejected.
    pub fn rescan(&mut self) {
        self.drives = services(c"IOBlockStorageDriver");
        // Mounted disk images are files on a real drive; counting them too
        // would count the same bytes twice.
        self.drives.retain(|d| {
            d.inherited("Protocol Characteristics")
                .and_then(|p| p.get("Physical Interconnect", as_text))
                .is_none_or(|link| link != "Virtual Interface")
        });
    }

    pub fn disk(&self) -> Option<Flow> {
        let statistics = |d: &Entry| d.property("Statistics");
        transferred(self.drives.iter().filter_map(statistics))
    }

    /// Hands `add` pids, and for how many nanoseconds a GPU has worked for them since
    /// the last time. Returns whether that is known here.
    pub fn gpu_work(&mut self, mut add: impl FnMut(i32, u64)) -> bool {
        let keys = ["AppUsage", "accumulatedGPUTime"].map(Cf::string);
        let [Some(usage), Some(time)] = &keys else {
            return false;
        };
        let mut all = Vec::new();
        for gpu in &self.gpus {
            // One left out would seem to be new the next time, with all it ever did.
            let list = (0..4).find_map(|_| gpu.children(c"IOService"));
            let Some(list) = list else { return false };
            all.extend(list);
        }
        let mut told = false;
        let mut current = Map::default();
        current.reserve(all.len());
        for entry in all {
            let Some(id) = entry.id() else { continue };
            let mut client = self.clients.remove(&id).unwrap_or_else(|| {
                let creator = entry.property("IOUserClientCreator");
                Client {
                    pid: creator.and_then(|c| creator_pid(&as_text(c.0)?)),
                    worked: 0,
                }
            });
            let account = || sum(&entry.property_named(usage)?, time);
            told |= client.settle(account, &mut add);
            current.insert(id, client);
        }
        self.clients = current;
        told
    }

    /// `busy` is what the driver says, which is only good for where `gpu_work` knows
    /// nothing: it is about the time since anybody last asked, so with two programs
    /// asking, both get nonsense.
    pub fn gpu(&self) -> Option<Gpu> {
        self.gpus
            .iter()
            .find_map(|g| load(&g.property("PerformanceStatistics")?))
    }
}

/// By all drives together, from the statistics of each.
fn transferred(drives: impl Iterator<Item = Cf>) -> Option<Flow> {
    drives
        .filter_map(|s| {
            Some(Flow {
                read: s.number("Bytes (Read)")?,
                written: s.number("Bytes (Write)")?,
            })
        })
        .reduce(|a, b| Flow {
            read: a.read + b.read,
            written: a.written + b.written,
        })
}

fn load(statistics: &Cf) -> Option<Gpu> {
    Some(Gpu {
        busy: (statistics.number("Device Utilization %")? as f64 / 100.0).min(1.0),
        memory: statistics.number("In use system memory").unwrap_or(0),
        memory_total: None,
    })
}

/// `(logical cpu id, cluster type)`, e.g. `(12, "P")`.
///
/// Core numbering does not follow speed: on an M5 Pro the fastest cores are
/// the last six, so this has to be looked up.
pub fn core_kinds() -> Vec<(usize, String)> {
    // SAFETY: a constant NUL-terminated path; a 0 entry is rejected.
    let cpus = unsafe { IORegistryEntryFromPath(0, c"IODeviceTree:/cpus".as_ptr()) };
    if cpus == 0 {
        return Vec::new();
    }
    let cpus = Entry(cpus).children(c"IODeviceTree").unwrap_or_default();
    cpus.iter()
        .filter_map(|c| {
            let id = as_u64(c.property("logical-cpu-id")?.0)?;
            Some((id as usize, as_text(c.property("cluster-type")?.0)?))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_property_is_none() {
        // Virtual Macs have no cluster types, for example.
        assert!(Cf::own(std::ptr::null()).is_none());
        let class = services(c"IOPlatformExpertDevice");
        assert!(class[0].property("wut has no such property").is_none());
        assert!(class[0].inherited("wut has no such property").is_none());
    }

    #[test]
    fn connections_to_a_gpu_belong_to_processes() {
        assert_eq!(creator_pid("pid 418, WindowServer"), Some(418));
        assert_eq!(creator_pid("pid 7, a, b"), Some(7));
        assert_eq!(creator_pid("WindowServer"), None);
        let mut r = Registry::new();
        let mut before = 0;
        // Virtual Macs have a GPU that does not tell.
        if !r.gpu_work(|pid, ns| {
            assert!(pid > 0);
            before += ns;
        }) {
            return;
        }
        let start = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut since = 0;
        assert!(r.gpu_work(|_, ns| since += ns));
        // Only what is new, which cannot be more than all the time there was.
        let most = start.elapsed().as_nanos() as u64 * 3 / 2 * r.gpus.len() as u64;
        assert!(since < most, "{since} ns of {most}, after {before}");
    }
}
