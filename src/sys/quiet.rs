//! Leaves processes alone while they do nothing.
//!
//! Most processes are idle most of the time, and asking the kernel about each
//! of them is most of what a refresh costs. One that has used no CPU for a
//! while is only read in a *sweep* over all quiet ones, and is watched closely
//! again as soon as it has done something.
//!
//! Sweeps come sooner when they are likely to find something: when the cores
//! were busy with more than the processes under watch account for. Counters are
//! cumulative, so waiting can delay a wake-up on screen but never lose any use.
//! A value that was not read again is passed on as such: taking it for a new
//! reading would squeeze what is found later into too short a time.

use crate::fast::{Nanos, MS};

/// Long enough that the last readings before it are all the same, over the
/// longest window that `model` takes a rate over (2 s).
const QUIET_AFTER: Nanos = 2500 * MS;
const SWEEP_EVERY: Nanos = 500 * MS;
/// With CPU time unaccounted for.
const SWEEP_SOONER: Nanos = 250 * MS;
const UNACCOUNTED: Nanos = 100 * MS;
/// Samples further apart than this all sweep.
const RESTS_UP_TO: Nanos = 2500 * MS;
/// A little slack, or a sample arriving 1 ms early would skip one more.
const SLACK: Nanos = 20 * MS;

/// The last reading of a counter that may be left alone for a while.
pub struct Reading<T> {
    pub value: T,
    read_at: Nanos,
    changed_at: Nanos,
}

#[derive(Clone, Copy, Default)]
pub struct Quiet {
    now: Nanos,
    sweeping: bool,
    swept_at: Nanos,
    /// How busy the cores had been, in nanoseconds: by the last sweep, and by
    /// the last sample.
    busy_then: Nanos,
    busy: Nanos,
    /// CPU time seen in processes since then.
    accounted: Nanos,
}

impl Quiet {
    /// Starts a sample. `busy` is what all cores together have worked since boot.
    /// With `catches_up`, there is at most one sweep in two samples, however far those
    /// are apart: whoever says so calls `catch_up` as well.
    pub fn begin(&mut self, now: Nanos, busy: Nanos, catches_up: bool) {
        let gap = now - self.now;
        // As of the last sample: nobody has been asked about the time since.
        let wait = if self.unaccounted() >= UNACCOUNTED {
            SWEEP_SOONER
        } else if catches_up && gap <= RESTS_UP_TO {
            SWEEP_EVERY.max(gap + gap / 2)
        } else {
            SWEEP_EVERY
        };
        (self.now, self.busy) = (now, busy);
        self.sweeping = now - self.swept_at + SLACK >= wait;
        if self.sweeping {
            self.swept();
        }
    }

    /// Call this once those under watch have been read. If the cores were busy with more
    /// than that, this sample becomes a sweep after all, and the others are read as well.
    #[cfg(any(target_os = "linux", test))]
    pub fn catch_up(&mut self) -> bool {
        if self.sweeping || self.unaccounted() < UNACCOUNTED {
            return false;
        }
        self.sweeping = true;
        self.swept();
        true
    }

    fn unaccounted(&self) -> Nanos {
        self.busy.saturating_sub(self.busy_then + self.accounted)
    }

    fn swept(&mut self) {
        (self.swept_at, self.busy_then, self.accounted) = (self.now, self.busy, 0);
    }

    /// Whether every process is read in this sample.
    #[cfg(target_os = "linux")]
    pub fn sweeping(&self) -> bool {
        self.sweeping
    }

    /// The last value, if that will do for now.
    pub fn wait<T: Copy>(&self, last: &Option<Reading<T>>) -> Option<T> {
        let r = last.as_ref()?;
        (!self.sweeping && self.now - r.changed_at >= QUIET_AFTER).then_some(r.value)
    }

    /// Keeps a new reading. `cpu` is what decides whether the process did anything.
    pub fn note<T: Copy>(&mut self, last: &mut Option<Reading<T>>, cpu: fn(&T) -> Nanos, value: T) {
        let mut changed_at = self.now;
        if let Some(r) = last {
            let used = cpu(&value).saturating_sub(cpu(&r.value));
            // What a sweep finds was used before it.
            if !self.sweeping {
                self.accounted += used;
            }
            if cpu(&value) == cpu(&r.value) {
                changed_at = r.changed_at;
            }
        }
        *last = Some(Reading {
            value,
            read_at: self.now,
            changed_at,
        });
    }

    /// Whether this reading is from the current sample.
    pub fn is_fresh<T>(&self, r: &Reading<T>) -> bool {
        r.read_at == self.now
    }

    /// The current value, or the last one if it can wait.
    #[cfg(any(target_os = "macos", test))]
    pub fn read<T: Copy>(
        &mut self,
        slot: &mut Option<Reading<T>>,
        cpu: fn(&T) -> Nanos,
        read: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        if let Some(value) = self.wait(slot) {
            return Some(value);
        }
        match read() {
            Some(value) => self.note(slot, cpu, value),
            None => *slot = None,
        }
        slot.as_ref().map(|r| r.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast::SEC;

    /// Samples one counter every `step` ms for 5 s, and returns when it was really read
    /// from 2.5 s on, which is when a counter that has not moved becomes a quiet one.
    fn reads(step: u64, value: fn(u64) -> u64, busy: fn(u64) -> u64) -> Vec<u64> {
        let (mut quiet, mut slot, mut out) = (Quiet::default(), None, Vec::new());
        for ms in (0..=5000).step_by(step as usize) {
            quiet.begin(SEC * 3600 + ms * MS, busy(ms) * MS, false);
            let got = quiet.read(
                &mut slot,
                |v| *v,
                || {
                    out.push(ms);
                    Some(value(ms) * MS)
                },
            );
            assert!(got.is_some());
        }
        let before = out.iter().filter(|ms| **ms < 2500).count() as u64;
        assert_eq!(before, 2500 / step, "watched closely at first");
        out.split_off(before as usize)
    }

    #[test]
    fn quiet_counters_are_read_less_often_until_they_move() {
        let idle = reads(250, |_| 5, |_| 0);
        assert_eq!(idle, [2500, 3000, 3500, 4000, 4500, 5000]);
        // It moves at 3.5 s: noticed by the next sweep, then followed again.
        let moved = reads(250, |ms| ms.max(3500), |_| 0);
        assert_eq!(moved, [2500, 3000, 3500, 4000, 4250, 4500, 4750, 5000]);
    }

    #[test]
    fn unexplained_cpu_time_brings_a_sweep_sooner() {
        // Two cores are busy from 4 s on, and nothing under watch explains it.
        let busy = |ms: u64| 2 * ms.saturating_sub(4000);
        let sooner = [2500, 3000, 3500, 4000, 4250, 4500, 4750, 5000];
        assert_eq!(reads(50, |_| 5, busy), sooner);
        // The same, but it is the watched process that keeps the core busy.
        let (mut quiet, mut hot, mut idle) = (Quiet::default(), None, None);
        let mut sweeps = Vec::new();
        for ms in (0..100).map(|i| i * 50) {
            quiet.begin(SEC * 3600 + ms * MS, ms * MS, false);
            quiet.read(&mut hot, |v| *v, || Some(ms * MS));
            let mut asked = false;
            quiet.read(
                &mut idle,
                |v| *v,
                || {
                    asked = true;
                    Some(0)
                },
            );
            if asked && ms > 2500 {
                sweeps.push(ms);
            }
        }
        assert_eq!(sweeps, [3000, 3500, 4000, 4500]);
    }

    #[test]
    fn far_apart_every_other_sample_sweeps_unless_there_is_something_to_find() {
        // When an idle counter is read, with a core busy from `busy_from` on.
        let sweeps = |step: u64, busy_from: u64| -> Vec<u64> {
            let (mut quiet, mut slot, mut out) = (Quiet::default(), None, Vec::new());
            for i in 0..12 {
                let ms = i * step;
                let busy = ms.saturating_sub(busy_from);
                quiet.begin(SEC * 3600 + ms * MS, busy * MS, true);
                if quiet.wait(&slot).is_none() || quiet.catch_up() {
                    quiet.note(&mut slot, |v| *v, 5);
                    out.push(i);
                }
            }
            out
        };
        assert_eq!(sweeps(2000, u64::MAX), [0, 1, 2, 4, 6, 8, 10]);
        assert_eq!(sweeps(1000, u64::MAX), [0, 1, 2, 4, 6, 8, 10]);
        assert_eq!(sweeps(4000, u64::MAX), (0..12).collect::<Vec<_>>());
        // It starts right after a sweep, and is found with the next sample.
        assert_eq!(sweeps(2000, 12_000), [0, 1, 2, 4, 6, 7, 8, 9, 10, 11]);
    }
}
