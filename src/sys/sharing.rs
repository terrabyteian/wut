//! Counts memory once that forked processes share.
//!
//! After a `fork` parent and child have the same pages until one of them writes to one.
//! The figures the kernel keeps at hand count those pages in full in every process, so an
//! app that forks after it has allocated would show a multiple of what it holds. Only
//! /proc/<pid>/smaps_rollup divides each page by the number of processes that have it. To
//! say so the kernel goes through all of the process's memory, half a second for 256 GB,
//! holding the lock that the process needs to allocate, and it only tells the owner and
//! root. So it is asked as little as will do:
//!
//! - Only about processes that can share: those that were forked and have not started
//!   another program since, and whom they were forked from. Anybody may see which those are.
//! - Only in families that could be shown `MATTERS` too high.
//! - Again only once something has changed in the family.
//! - By a thread of its own, every few seconds, and less often the longer it takes. That is
//!   for each family: many that are at work cost more together.
//!
//! In between, the last reading stands. Whoever is new has no figure yet, as what it has is
//! in the figures of the others. What somebody had who is gone is still there, or most of
//! it: whom it was forked from is shown with it. So the sum does not fall and rise with
//! every worker that is replaced.
//!
//! Not found is who shares with whom if the process between them has ended: with the child
//! of a child, or between children that also have sessions of their own. They are shown
//! with all they have.

use super::{Footing, ProcKey};
use crate::fast::{Map, Nanos, SEC};

/// Bytes that a family can be off by without a mark, and without being read at all.
const MATTERS: u64 = 16 << 20;
const EVERY: Nanos = 3 * SEC;
/// For each second of reading, this many without: at most a percent of a core a family.
const REST: u64 = 100;
/// The kernel's count of pages can drift by a few while a process does nothing.
const DRIFT: u64 = 1 << 20;

/// The memory of a process, each page divided by the number of processes that have it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Reading {
    share: u64,
    /// The same without dividing.
    all: u64,
    /// Before Linux 5.4 the share is only known together with that of files.
    exact: bool,
}

impl Reading {
    /// From /proc/<pid>/smaps_rollup.
    pub fn parse(text: &str) -> Option<Self> {
        let get = |name: &str| {
            let line = text.lines().find_map(|l| l.strip_prefix(name))?;
            let kb = line.trim().strip_suffix(" kB")?.parse::<u64>().ok()?;
            Some(kb * 1024)
        };
        let (share, all) = (get("Pss_Anon:"), get("Anonymous:")?);
        Some(Reading {
            // Without files it is no more than if it shared nothing.
            share: share.or_else(|| get("Pss:"))?.min(all),
            all,
            exact: share.is_some(),
        })
    }
}

/// What is known of a process without asking for more.
#[derive(Clone, Copy, Debug, Default)]
pub struct Held {
    /// Resident memory that is not of files or meant to be shared.
    pub private: u64,
    /// Page faults so far: it does not get or change any memory without one.
    pub faults: u64,
    /// Size of the program's code. A fork has the same as whom it was forked from.
    pub code: u64,
    /// Has not started a program of its own since the fork.
    pub forked: bool,
    pub parent: i32,
    pub session: i32,
}

/// One process, for `settle`.
pub trait Holder {
    fn key(&self) -> ProcKey;
    fn held(&self) -> Held;
}

enum Answer {
    NotYet,
    Refused,
    Told(Reading),
}

struct Watched {
    family: i32,
    answer: Answer,
    private: u64,
    faults: u64,
    /// The same two when it was last asked about.
    then: Option<(u64, u64)>,
    seen: u64,
}

/// Processes that share memory, in whatever apps they are.
#[derive(Default)]
struct Family {
    /// Whom the others were forked from.
    head: i32,
    /// Memory of the others, which can all be somebody else's too.
    copies: u64,
    /// Of those not read yet, and of those that the kernel keeps from us.
    unread: u64,
    refused: u64,
    /// By how much the others have grown or shrunk since they were asked about.
    grown: u64,
    /// What those had at the last reading that are gone since, or that were not in it.
    left: u64,
    changed: bool,
    /// What the last reading adds up to.
    total: Option<u64>,
    /// That was far from the one before.
    moving: bool,
    asked: bool,
    next: Nanos,
    watched: bool,
}

/// Whom to read together, for `take` with the same number.
pub type Ask = (i32, Vec<ProcKey>);

#[derive(Default)]
pub struct Sharing {
    watched: Map<ProcKey, Watched>,
    families: Map<i32, Family>,
    sample: u64,
}

impl Sharing {
    /// Puts in the figures of those that share memory. `forked` are all who have
    /// `Held::forked`. Returns whom to read now.
    pub fn settle<T: Holder>(
        &mut self,
        now: Nanos,
        all: &Map<i32, T>,
        forked: &[i32],
        mut set: impl FnMut(&T, u64, Footing),
    ) -> Vec<Ask> {
        if forked.is_empty() && self.watched.is_empty() {
            return Vec::new();
        }
        self.sample += 1;
        for f in self.families.values_mut() {
            (f.copies, f.unread, f.refused, f.grown) = (0, 0, 0, 0);
        }
        let origins = origins(all, forked);
        let mut members = Vec::with_capacity(origins.len());
        for &pid in origins.keys() {
            let mut head = pid;
            // Far more than there ever are, should pids form a circle.
            for _ in 0..1000 {
                let Some(&up) = origins.get(&head) else {
                    break;
                };
                head = up;
            }
            // A family stays the same when its head ends and another takes over.
            let known = self.watched.get(&all[&head].key());
            let id = known.map_or(head, |w| w.family);
            let f = self.families.entry(id).or_default();
            f.head = head;
            f.copies += all[&pid].held().private;
            members.push((pid, id));
        }
        for (pid, id) in members {
            let f = self.families.get_mut(&id).expect("made above");
            // One that is close to the limit does not go back and forth.
            if f.copies >= if f.watched { MATTERS / 2 } else { MATTERS } {
                for t in [&all[&pid], &all[&f.head]] {
                    let Held {
                        private, faults, ..
                    } = t.held();
                    let w = self.watched.entry(t.key()).or_insert(Watched {
                        family: id,
                        answer: Answer::NotYet,
                        private,
                        faults,
                        then: None,
                        seen: 0,
                    });
                    (w.private, w.faults) = (private, faults);
                    (w.family, w.seen) = (id, self.sample);
                }
            }
        }
        let (families, sample) = (&mut self.families, self.sample);
        self.watched.retain(|_, w| {
            let f = families
                .get_mut(&w.family)
                .expect("as long as it has members");
            let grown = w.then.map(|(private, _)| private.abs_diff(w.private));
            match w.answer {
                // It has ended, or started another program.
                _ if w.seen != sample => {
                    f.changed = true;
                    if let Answer::Told(r) = w.answer {
                        f.left += r.share;
                    }
                }
                Answer::NotYet => f.unread += w.private,
                Answer::Refused => f.refused += w.private,
                Answer::Told(_) => f.grown += grown.unwrap_or(0),
            }
            let faulted = w.then.is_none_or(|(_, faults)| faults != w.faults);
            f.changed |= faulted || grown >= Some(DRIFT);
            w.seen == sample
        });
        for f in families.values_mut() {
            f.watched = false;
            // Until it has been read again, also while that is under way.
            f.moving |= f.grown >= MATTERS;
        }
        for (key, w) in &self.watched {
            let f = families.get_mut(&w.family).expect("as above");
            f.watched = true;
            let is_head = key.pid == f.head;
            let (figure, footing) = match w.answer {
                // Once we know that others are kept from us, this one will be too.
                Answer::NotYet if is_head || f.refused >= MATTERS => (w.private, Footing::Estimate),
                Answer::NotYet => (0, Footing::NotYet),
                Answer::Refused if f.refused < MATTERS => (w.private, Footing::Sure),
                Answer::Refused => (w.private, Footing::Estimate),
                Answer::Told(r) => {
                    let left = if is_head { f.left } else { 0 };
                    let steady = f.unread + f.left + f.grown < MATTERS && !f.moving;
                    let sure = r.exact && steady;
                    let footing = if sure {
                        Footing::Sure
                    } else {
                        Footing::Estimate
                    };
                    (r.share + left, footing)
                }
            };
            set(&all[&key.pid], figure, footing);
        }
        families.retain(|_, f| f.watched);

        let mut asks = Vec::new();
        for (&id, f) in families {
            if f.asked || now < f.next || !(f.changed || f.moving) {
                continue;
            }
            (f.asked, f.changed) = (true, false);
            let mut whom = Vec::new();
            for (key, w) in self.watched.iter_mut().filter(|(_, w)| w.family == id) {
                w.then = Some((w.private, w.faults));
                whom.push(*key);
            }
            // The head last: it then has what those had that ended in the meantime.
            whom.sort_by_key(|k| k.pid == f.head);
            asks.push((id, whom));
        }
        asks
    }

    /// What came of a reading that `settle` asked for, and how long it took.
    pub fn take(
        &mut self,
        now: Nanos,
        id: i32,
        took: Nanos,
        told: Vec<(ProcKey, Option<Reading>)>,
    ) {
        let Some(f) = self.families.get_mut(&id) else {
            return;
        };
        (f.asked, f.left) = (false, 0);
        f.next = now + EVERY.max(took * REST);
        let (mut total, mut most) = (0, 0);
        for (key, reading) in told {
            let share = reading.map_or(0, |r| r.share);
            total += share;
            most = reading.map_or(most, |r| most.max(r.all));
            match self.watched.get_mut(&key) {
                Some(w) => w.answer = reading.map_or(Answer::Refused, Answer::Told),
                None => f.left += share,
            }
        }
        // All of that is there. If it is not in the sum, others have a part of it: who was
        // forked since `settle`, or who is not known to belong here.
        f.left += most.saturating_sub(total);
        total = total.max(most);
        f.moving = f.total.is_some_and(|t| t.abs_diff(total) >= MATTERS);
        f.total = Some(total);
    }
}

/// Each forked process with the one it shares memory with: its parent, or if that is gone,
/// the oldest that is left of those that were forked with it.
fn origins<T: Holder>(all: &Map<i32, T>, forked: &[i32]) -> Map<i32, i32> {
    let mut links = Map::default();
    let mut orphans = Vec::new();
    for &pid in forked {
        let Some(t) = all.get(&pid).filter(|t| t.held().private > 0) else {
            continue;
        };
        let (held, born) = (t.held(), t.key().start_us);
        // Whoever took it in, such as init, is another program. And one that is younger
        // only has the pid of the parent.
        let is_parent = |p: &&T| {
            let other = p.held();
            other.code == held.code && other.private > 0 && p.key().start_us <= born
        };
        if all.get(&held.parent).filter(is_parent).is_some() {
            links.insert(pid, held.parent);
        } else {
            // A service that has cut itself loose from its parent has a session of its own.
            orphans.push(((held.session, held.code), born, pid));
        }
    }
    orphans.sort_unstable();
    for kin in orphans.chunk_by(|a, b| a.0 == b.0) {
        links.extend(kin[1..].iter().map(|o| (o.2, kin[0].2)));
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fast::MS;

    const MB: u64 = 1 << 20;
    const ALL: [i32; 4] = [10, 11, 12, 13];

    struct Proc(ProcKey, Held);
    impl Holder for Proc {
        fn key(&self) -> ProcKey {
            self.0
        }
        fn held(&self) -> Held {
            self.1
        }
    }

    /// Some processes, and what is shown of them.
    #[derive(Default)]
    struct Machine {
        all: Map<i32, Proc>,
        sharing: Sharing,
        now: Nanos,
        shown: Map<i32, (u64, Footing)>,
        asked: Vec<Ask>,
    }

    impl Machine {
        fn new() -> Self {
            Machine {
                now: 3600 * SEC,
                ..Machine::default()
            }
        }
        /// `parent` 1 is init, which is another program, and 0 who was not forked.
        fn start(&mut self, pid: i32, parent: i32, mb: u64) {
            let key = ProcKey {
                pid,
                start_us: pid as u64,
            };
            let held = Held {
                private: mb * MB,
                code: 7,
                forked: parent != 0,
                parent,
                session: 1,
                faults: 0,
            };
            self.all.insert(pid, Proc(key, held));
        }
        fn held(&mut self, pid: i32) -> &mut Held {
            &mut self.all.get_mut(&pid).unwrap().1
        }
        /// A sample, a while after the last one. Returns the pids to read.
        fn sample(&mut self, ms: u64) -> Vec<i32> {
            self.now += ms * MS;
            let forked = self.all.values().filter(|p| p.1.forked);
            let forked: Vec<i32> = forked.map(|p| p.0.pid).collect();
            let raw = self.all.values();
            let raw = raw.map(|p| (p.0.pid, (p.1.private, Footing::Sure)));
            self.shown = raw.collect();
            let shown = &mut self.shown;
            let set = |p: &Proc, bytes, footing| {
                shown.insert(p.0.pid, (bytes, footing));
            };
            let asks = self.sharing.settle(self.now, &self.all, &forked, set);
            let mut pids: Vec<i32> = asks.iter().flat_map(|a| &a.1).map(|k| k.pid).collect();
            pids.sort();
            self.asked.extend(asks);
            pids
        }
        /// Samples until it asks. Returns how many milliseconds that took.
        fn until_asked(&mut self) -> u64 {
            let start = self.now;
            while self.sample(250).is_empty() {
                assert!(self.now - start < 200 * SEC, "it never asks");
            }
            (self.now - start) / MS
        }
        /// Answers the oldest question: `share` in MB, or `None` if it is refused.
        fn tell(&mut self, took: Nanos, share: impl Fn(i32) -> Option<u64>) {
            let (id, whom) = self.asked.remove(0);
            let one = |key: ProcKey| {
                let share = share(key.pid).map(|mb| mb * MB);
                let exact = true;
                let all = share.unwrap_or(0);
                (key, share.map(|share| Reading { share, all, exact }))
            };
            let told = whom.into_iter().map(one).collect();
            self.sharing.take(self.now, id, took, told);
        }
        /// In MB, and whether all of it is sure, with the next sample.
        fn total(&mut self) -> (u64, bool) {
            self.sample(1);
            let known = self.shown.values().filter(|s| s.1 != Footing::NotYet);
            let sure = known.clone().all(|s| s.1 == Footing::Sure);
            (known.map(|s| s.0).sum::<u64>() / MB, sure)
        }
    }

    /// A parent with 400 MB and three children that have written to none of it.
    fn forky() -> Machine {
        let mut m = Machine::new();
        m.start(10, 0, 400);
        for pid in 11..14 {
            m.start(pid, 10, 400);
        }
        m
    }

    fn forky_read() -> Machine {
        let mut m = forky();
        assert_eq!(m.sample(0), ALL);
        m.tell(MS, |_| Some(100));
        assert_eq!(m.total(), (400, true));
        m
    }

    /// As Linux 7.2 wrote it for one of nine processes that have 400 MB together.
    const ROLLUP: &str = "\
aaaacc5b0000-ffffd68f5000 ---p 00000000 00:00 0                          [rollup]
Rss:              415292 kB
Pss:               46157 kB
Pss_Dirty:         45980 kB
Pss_Anon:          45978 kB
Pss_File:            179 kB
Pss_Shmem:             0 kB
Shared_Clean:       2628 kB
Shared_Dirty:     412524 kB
Private_Clean:         0 kB
Private_Dirty:       140 kB
Referenced:       415292 kB
Anonymous:        412664 kB
KSM:                   0 kB
Swap:                  0 kB
SwapPss:               0 kB
";

    #[test]
    fn the_share_of_a_process_is_read_from_the_kernels_text() {
        let r = Reading::parse(ROLLUP).unwrap();
        assert_eq!((r.share, r.all), (45_978 << 10, 412_664 << 10));
        assert!(r.exact);
        // Before Linux 5.4: with what it has of files, so at most this much.
        let lines = ROLLUP.lines().filter(|l| !l.starts_with("Pss_"));
        let old = lines.map(|l| format!("{l}\n")).collect::<String>();
        let r = Reading::parse(&old).unwrap();
        assert_eq!((r.share, r.exact), (46_157 << 10, false));
        let files = old.replace("Anonymous:        412664", "Anonymous:             9");
        assert_eq!(Reading::parse(&files).unwrap().share, 9 << 10);
        assert_eq!(Reading::parse(""), None);
        assert_eq!(Reading::parse("Anonymous: 5 kB\n"), None);
    }

    #[test]
    fn shared_memory_is_counted_once_and_never_as_a_multiple() {
        let mut m = forky();
        // Nobody knows yet what the children have of their own.
        assert_eq!(m.sample(0), ALL);
        assert_eq!(m.asked[0].1[3].pid, 10, "the parent is read last");
        assert_eq!(m.total(), (400, false));
        assert_eq!(m.shown[&11].1, Footing::NotYet);
        // It takes a while, and is not asked for twice.
        m.held(11).faults += 1;
        assert_eq!(m.sample(4000), []);
        m.tell(MS, |_| Some(100));
        assert_eq!(m.total(), (400, true));
        assert_eq!(m.shown[&11], (100 * MB, Footing::Sure));
    }

    #[test]
    fn only_who_can_be_far_off_is_read() {
        let mut m = Machine::new();
        // Many of one program that were started one by one, and a single service.
        for pid in 100..120 {
            m.start(pid, 0, 300);
        }
        m.start(50, 1, 5000);
        // Forked, but the error is 15 MB at most.
        m.start(10, 0, 5);
        for pid in 11..14 {
            m.start(pid, 10, 5);
        }
        assert_eq!(m.sample(0), []);
        assert!(m.total().1);
        m.start(14, 10, 5);
        assert_eq!(m.sample(250), [10, 11, 12, 13, 14]);
        // Around the limit it does not come and go.
        m.tell(MS, |_| Some(1));
        m.all.remove(&14);
        m.sample(250);
        assert_eq!(m.shown[&11], (MB, Footing::Sure));
    }

    #[test]
    fn reading_is_repeated_when_something_has_changed_and_not_too_often() {
        let mut m = forky_read();
        assert!((0..100).all(|_| m.sample(250).is_empty()));
        // Any page fault counts, and any other size.
        m.held(11).faults += 1;
        assert_eq!(m.sample(250), ALL);
        m.tell(MS, |_| Some(100));
        m.held(11).private -= MB;
        assert_eq!(m.until_asked(), 3000);
        // The kernel's count is not exact to the page.
        m.tell(MS, |_| Some(100));
        m.held(11).private -= 4096;
        assert!((0..100).all(|_| m.sample(250).is_empty()));
        m.held(11).faults += 1;
        assert_eq!(m.sample(250), ALL);
        // 100 ms, as for 64 GB.
        m.tell(100 * MS, |_| Some(100));
        m.held(11).faults += 1;
        assert_eq!(m.until_asked(), 10_000);
        // Not even a new process changes that.
        m.tell(100 * MS, |_| Some(100));
        m.start(14, 10, 400);
        assert_eq!(m.until_asked(), 10_000);
    }

    #[test]
    fn a_family_that_is_slow_to_read_does_not_hold_up_another() {
        let mut m = forky();
        m.start(20, 0, 60);
        m.start(21, 20, 60);
        assert_eq!(m.sample(0), [10, 11, 12, 13, 20, 21]);
        for _ in 0..2 {
            let large = m.asked[0].1.len() == 4;
            let (took, share) = if large { (SEC, 100) } else { (MS, 30) };
            m.tell(took, |_| Some(share));
        }
        m.held(11).faults += 1;
        m.held(21).faults += 1;
        assert_eq!(m.until_asked(), 3000);
        assert_eq!(m.asked[0].1.len(), 2);
        assert_eq!(m.sample(97_000), [10, 11, 12, 13]);
    }

    #[test]
    fn between_readings_the_last_one_stands() {
        let mut m = forky_read();
        // It allocates 5 MB and writes to 200 that it shared, which nobody sees.
        let held = m.held(11);
        (held.private, held.faults) = (405 * MB, 60_000);
        assert_eq!(m.sample(250), []);
        assert_eq!(m.total(), (400, true));
        // Once that is read it shows, with a mark as it may go on like that.
        m.until_asked();
        let now = |pid| Some(if pid == 11 { 255 } else { 116 });
        m.tell(MS, now);
        assert_eq!(m.total(), (603, false));
        // It does not take another change for the mark to go.
        assert!(m.until_asked() >= 2750);
        m.tell(MS, now);
        assert_eq!(m.total(), (603, true));
        assert!((0..100).all(|_| m.sample(250).is_empty()));
        // A little more or less from one reading to the next is no reason for one.
        m.held(11).faults += 1;
        m.until_asked();
        m.tell(MS, |pid| Some(now(pid).unwrap() + 3));
        assert_eq!(m.total(), (615, true));
    }

    #[test]
    fn it_is_marked_as_soon_as_somebody_grows_or_shrinks() {
        let mut m = forky_read();
        m.held(11).private += 10 * MB;
        assert_eq!(m.total(), (400, true));
        // Together with a newcomer that is too much.
        m.start(14, 10, 10);
        assert_eq!(m.total(), (400, false));
        m.all.remove(&14);
        assert_eq!(m.total(), (400, true));
        m.held(12).private -= 10 * MB;
        assert_eq!(m.total(), (400, false));
        // Also while it is being read, and not longer.
        m.until_asked();
        assert_eq!(m.total(), (400, false));
        m.tell(MS, |_| Some(100));
        assert_eq!(m.total(), (400, true));
    }

    /// The memory of a worker that ends is still there: the others have it.
    #[test]
    fn the_total_does_not_fall_when_workers_are_replaced() {
        for started_another_program in [false, true] {
            let mut m = forky_read();
            for (old, new) in [(11, 14), (12, 15), (13, 16)] {
                if started_another_program {
                    (m.held(old).forked, m.held(old).private) = (false, 0);
                } else {
                    m.all.remove(&old);
                }
                m.start(new, 10, 400);
                assert_eq!(m.sample(250), []);
                assert_eq!(m.shown[&new].1, Footing::NotYet);
                assert_eq!(m.total(), (400, false));
            }
            m.until_asked();
            // These two end while it is read, one before its turn and one after.
            m.all.remove(&14);
            m.all.remove(&15);
            m.tell(MS, |pid| (pid != 14).then_some(133));
            assert_eq!(m.total(), (399, false));
        }
    }

    /// Such as those that were forked after the question and before the answer.
    #[test]
    fn the_total_is_never_less_than_what_one_of_them_has() {
        let mut m = forky();
        m.sample(0);
        let (id, whom) = m.asked.remove(0);
        let (share, all, exact) = (40 * MB, 400 * MB, true);
        let told = whom
            .into_iter()
            .map(|k| (k, Some(Reading { share, all, exact })));
        m.sharing.take(m.now, id, MS, told.collect());
        assert_eq!(m.total(), (400, false));
        assert_eq!(m.shown[&10].0, 280 * MB);
        // The same 400 MB, this time with all who have them, are no change.
        m.held(11).faults += 1;
        m.until_asked();
        m.tell(MS, |_| Some(100));
        assert_eq!(m.total(), (400, true));
    }

    #[test]
    fn few_that_come_and_go_leave_no_mark() {
        let mut m = forky_read();
        m.held(13).private = 5 * MB;
        m.until_asked();
        m.tell(MS, |pid| Some(if pid == 13 { 2 } else { 132 }));
        m.start(14, 10, 5);
        m.all.remove(&13);
        assert_eq!(m.total(), (398, true));
        assert_eq!(m.shown[&14].1, Footing::NotYet);
    }

    #[test]
    fn a_large_newcomer_leaves_a_mark() {
        let mut m = forky_read();
        m.start(14, 10, 400);
        assert_eq!(m.total(), (400, false));
        assert_eq!(m.shown[&14].1, Footing::NotYet);
    }

    #[test]
    fn whoever_is_left_alone_shares_nothing() {
        let mut m = forky_read();
        m.all.retain(|pid, _| *pid == 10);
        assert_eq!(m.sample(250), []);
        assert_eq!(m.shown[&10], (400 * MB, Footing::Sure));
    }

    #[test]
    fn what_the_kernel_keeps_from_us_is_an_estimate_if_it_matters() {
        let mut m = forky();
        m.sample(0);
        m.tell(MS, |_| None);
        assert_eq!(m.total(), (1600, false));
        // It is asked again when something has changed, as that can be the reason.
        assert_eq!(m.sample(9000), []);
        m.held(13).private = 2 * MB;
        assert_eq!(m.sample(250), ALL);
        // Only one small process is refused.
        m.tell(MS, |pid| (pid != 13).then_some(100));
        assert!(!m.total().1);
        assert_eq!(m.shown[&13], (2 * MB, Footing::Sure));
        m.until_asked();
        m.tell(MS, |pid| (pid != 13).then_some(100));
        assert_eq!(m.total(), (302, true));
    }

    #[test]
    fn whoever_joins_those_that_are_kept_from_us_is_shown_at_once() {
        let mut m = forky();
        m.sample(0);
        m.tell(MS, |_| None);
        m.start(14, 10, 400);
        assert_eq!(m.sample(250), []);
        assert_eq!(m.total(), (2000, false));
        assert_eq!(m.shown[&14], (400 * MB, Footing::Estimate));
    }

    #[test]
    fn before_linux_5_4_the_share_is_an_estimate() {
        let mut m = forky();
        m.sample(0);
        let (id, whom) = m.asked.remove(0);
        let (share, all, exact) = (100 * MB, 400 * MB, false);
        let told = whom
            .into_iter()
            .map(|k| (k, Some(Reading { share, all, exact })));
        m.sharing.take(m.now, id, MS, told.collect());
        assert_eq!(m.total(), (400, false));
    }

    #[test]
    fn those_whose_parent_has_ended_still_share_with_each_other() {
        let mut m = forky_read();
        m.start(1, 0, 9);
        m.held(1).code = 1;
        m.all.remove(&10);
        for pid in 11..14 {
            m.held(pid).parent = 1;
        }
        // It is still the same family, and has what the parent had.
        assert_eq!(m.sample(250), []);
        assert_eq!(m.total(), (409, false));
        // The oldest stands in for it, whoever else comes.
        assert_eq!(m.shown[&11].0, 200 * MB);
        m.until_asked();
        assert_eq!(m.asked[0].1.len(), 3);
        // Two services of one program have nothing to do with each other.
        let mut m = Machine::new();
        m.start(20, 1, 900);
        m.start(21, 1, 900);
        m.held(21).session = 21;
        assert_eq!(m.sample(0), []);
        assert_eq!(m.total(), (1800, true));
    }

    /// Whoever has the pid of the parent now has nothing to do with the child.
    #[test]
    fn nobody_is_the_child_of_somebody_younger() {
        let mut m = Machine::new();
        m.start(10, 0, 400);
        m.start(11, 10, 400);
        m.all.get_mut(&10).unwrap().0.start_us = 12;
        assert_eq!(m.sample(0), []);
        assert_eq!(m.total(), (800, true));
    }

    #[test]
    fn an_answer_about_a_former_process_is_not_for_the_one_with_its_pid() {
        let mut m = forky();
        m.sample(0);
        m.all.get_mut(&11).unwrap().0.start_us = 99;
        m.sample(250);
        m.tell(MS, |_| Some(100));
        assert_eq!(m.total(), (400, false));
        assert_eq!(m.shown[&11].1, Footing::NotYet);
    }
}
