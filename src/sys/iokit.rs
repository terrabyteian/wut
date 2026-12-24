//! The few IORegistry values wut needs: drive counters, GPU load, core kinds.

use std::ffi::{c_char, c_void, CStr, CString};

use super::{Flow, Gpu};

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
        let key = Cf::string(key)?;
        // SAFETY: the type is checked before use; the borrowed value cannot
        // outlive `self` because `read` returns an owned `T`.
        unsafe {
            if CFGetTypeID(self.0) != CFDictionaryGetTypeID() {
                return None;
            }
            let v = CFDictionaryGetValue(self.0, key.0);
            if v.is_null() {
                None
            } else {
                read(v)
            }
        }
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
        let key = Cf::string(key)?;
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
}

fn drain(iterator: IoObject) -> Vec<Entry> {
    let it = Entry(iterator);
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
        drain(it)
    } else {
        Vec::new()
    }
}

/// Registry handles that are worth keeping between samples.
pub struct Registry {
    drives: Vec<Entry>,
    gpus: Vec<Entry>,
}

impl Registry {
    pub fn new() -> Self {
        let mut r = Registry {
            drives: Vec::new(),
            gpus: services(c"IOAccelerator"),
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
        self.drives
            .iter()
            .filter_map(|d| {
                let s = d.property("Statistics")?;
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

    pub fn gpu(&self) -> Option<Gpu> {
        self.gpus.iter().find_map(|g| {
            let s = g.property("PerformanceStatistics")?;
            Some(Gpu {
                busy: (s.number("Device Utilization %")? as f64 / 100.0).min(1.0),
                memory: s.number("In use system memory").unwrap_or(0),
                memory_total: None,
            })
        })
    }
}

/// `(logical cpu id, cluster type)`, e.g. `(12, "P")`.
///
/// Core numbering does not follow speed: on an M5 Pro the fastest cores are
/// the last six, so this has to be looked up.
pub fn core_kinds() -> Vec<(usize, String)> {
    let mut it = 0;
    // SAFETY: constant NUL-terminated paths; a 0 entry is rejected.
    let rc = unsafe {
        let cpus = IORegistryEntryFromPath(0, c"IODeviceTree:/cpus".as_ptr());
        if cpus == 0 {
            return Vec::new();
        }
        let cpus = Entry(cpus);
        IORegistryEntryGetChildIterator(cpus.0, c"IODeviceTree".as_ptr(), &mut it)
    };
    if rc != KERN_SUCCESS {
        return Vec::new();
    }
    drain(it)
        .iter()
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
}
