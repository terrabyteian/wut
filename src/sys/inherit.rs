//! Takes back out of a parent's disk counters what its children did.
//!
//! When a process collects a child that has ended, Linux adds all that the child has
//! read and written to the parent's own counters, with what the child had collected
//! itself. The child had a row that showed it, so on the parent it would be shown again,
//! and as if it had all happened at once. So what a child was last seen to have done is
//! taken off its parent's counters once it is gone.
//!
//! But a child that is gone need not have been collected: a parent can tell the kernel
//! not to bother, and an orphan goes to somebody else. The counters alone do not show
//! that, as a parent can also use the disk itself. The page faults help: in the same step
//! the kernel adds those of the child to a count that only collected children go into.
//! So a child only counts as collected if all it had, faults included, fits into what
//! its parent has got since.
//!
//! That leaves three errors. In none of them does a counter step back.
//! - Use is shown twice, once each. This is the lesser error, so it is preferred where
//!   there is a choice: for a child without any faults, for one that ended after it was
//!   read but before its parent was, in one sample, and for all children that are gone if
//!   they do not fit together. An orphan can be shown again on init.
//! - Use is shown late. A child that fits into the last reading of its parent is taken
//!   off at once, or there would be a burst. If the next reading does not confirm it, it
//!   is given back.
//! - Use is never shown. If a process and its parent end in one sample, nobody knows
//!   whether the parent has collected it and passed it on, or left it to init. If it
//!   fits it is taken for passed on, or every build and `sh -c` would show it twice. But
//!   it also fits if the ancestor that is left has used the disk that much itself, and
//!   has collected others with that many faults. Then as much of the ancestor's own use
//!   is missing for good: at most what the lost process had done, and at most what the
//!   ancestor's counters have grown by in the readings before and after.
//!
//! Children that nobody saw stay with their parent, and so does what a child did after
//! it was last read. There is no better place for it. Linux 7 has children that nobody
//! collects even if the parent does so with others (CLONE_AUTOREAP). Under a busy parent
//! they should fit by mistake just like a process that was lost; that has not been tried.

use super::Flow;
use crate::fast::Map;

/// What passes from a child to its parent.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tally {
    pub disk: Flow,
    pub faults: u64,
}

impl Tally {
    fn each(self, other: Tally, f: fn(u64, u64) -> u64) -> Tally {
        Tally {
            disk: Flow {
                read: f(self.disk.read, other.disk.read),
                written: f(self.disk.written, other.disk.written),
            },
            faults: f(self.faults, other.faults),
        }
    }
    fn plus(self, other: Tally) -> Tally {
        self.each(other, u64::saturating_add)
    }
    fn less(self, other: Tally) -> Tally {
        self.each(other, u64::saturating_sub)
    }
    fn fits(self, room: Tally) -> bool {
        self.less(room) == Tally::default()
    }
    fn disk_fits(self, room: Tally) -> bool {
        self.less(room).disk == Flow::default()
    }
}

/// Children that are gone.
#[derive(Clone, Copy, Debug, Default)]
struct Gone {
    /// Those that can be in the parent's last reading already.
    early: Tally,
    /// Those that cannot, as it has not grown by that much.
    late: Tally,
}

impl Gone {
    fn plus(self, other: Gone) -> Gone {
        Gone {
            early: self.early.plus(other.early),
            late: self.late.plus(other.late),
        }
    }
    /// What is still to come if the last reading grew by `grown`.
    fn missing(self, grown: Tally) -> Tally {
        self.late.plus(self.early.less(grown))
    }
}

#[derive(Debug, Default)]
struct Due {
    /// This was their parent when they ended, so it has collected them if it collects
    /// any.
    children: Gone,
    /// Their parent was gone too. It may have collected them and passed them on, or
    /// left them to somebody else.
    others: Gone,
}

/// The disk counters of one process.
#[derive(Debug, Default)]
pub struct Account {
    /// With the pid, this says which process it is.
    start_us: u64,
    /// Its parent, as of when it was last looked at.
    pub parent: i32,
    /// Its own page faults then, without those of children it had collected.
    pub faults: u64,
    /// The last reading; nothing before the first.
    raw: Tally,
    /// What of that children have done, as far as they were seen to.
    inherited: Tally,
    /// What `raw` has grown by in the last reading, less what children explain that were
    /// gone before it.
    grown: Tally,
    /// Whoever was gone since. The next reading tells whether it has collected them.
    due: Option<Box<Due>>,
    /// The sample of the last reading.
    read_in: u64,
}

impl Account {
    pub fn new(start_us: u64) -> Self {
        Account {
            start_us,
            ..Account::default()
        }
    }

    /// Takes a new reading, with the page faults of collected children, and returns what
    /// the process has done itself. That only ever grows: no more is taken off than has
    /// just come on top.
    pub fn read(&mut self, raw: Tally, sample: u64) -> Flow {
        let before = self.grown;
        self.grown = raw.less(self.raw);
        (self.raw, self.read_in) = (raw, sample);
        // The kernel hands over a child's counters before it removes the child, and all
        // of them at once. So if they are not in this reading, they will never come.
        if let Some(due) = self.due.take() {
            for gone in [due.children.plus(due.others), due.children] {
                let missing = gone.missing(before);
                if missing.fits(self.grown) {
                    self.inherited = self.inherited.plus(gone.early).plus(gone.late);
                    self.grown = self.grown.less(missing);
                    break;
                }
            }
        }
        self.own()
    }

    fn own(&self) -> Flow {
        // Until the next reading tells, take off what can be in this one.
        let due = self.due.as_ref();
        let early = due.map_or(Tally::default(), |d| {
            let all = d.children.early.plus(d.others.early);
            all.each(self.grown, u64::min)
        });
        self.raw.less(self.inherited).less(early).disk
    }

    /// A process is gone that had this much.
    fn inherit(&mut self, estate: Tally, is_child: bool, sample: u64) {
        // The faults are read a moment before the rest, so they can lack one that is in it.
        let is_early = self.read_in == sample && estate.disk_fits(self.grown);
        let due = self.due.get_or_insert_default();
        let gone = if is_child {
            &mut due.children
        } else {
            &mut due.others
        };
        let part = if is_early {
            &mut gone.early
        } else {
            &mut gone.late
        };
        *part = part.plus(estate);
    }
}

/// Hands what the processes in `gone` had on to whoever may have collected them. Both
/// maps go by pid. `changed` gets each process that was read in this sample and may have
/// some of it in that reading already, and what is left as its own.
pub fn settle<T>(
    all: &mut Map<i32, T>,
    gone: &Map<i32, Account>,
    sample: u64,
    account: fn(&mut T) -> &mut Account,
    mut changed: impl FnMut(&mut T, Flow),
) {
    // Who is left of the ancestors of each, so that a long line is only walked once.
    let mut heirs: Map<i32, Option<i32>> = Map::default();
    let mut line = Vec::new();
    for (&pid, child) in gone {
        let mut at = pid;
        let heir = loop {
            if let Some(heir) = heirs.get(&at) {
                break *heir;
            }
            // For now; should pids ever form a circle, it ends here.
            heirs.insert(at, None);
            line.push(at);
            let last = &gone[&at];
            // Whoever is younger than its child only has the pid of the parent.
            let is_parent = |a: &Account| a.start_us <= last.start_us;
            let parent = all.get_mut(&last.parent);
            if parent.is_some_and(|t| is_parent(account(t))) {
                break Some(last.parent);
            }
            // If the parent is gone too, it may have passed this on with its own.
            if !gone.get(&last.parent).is_some_and(is_parent) {
                break None;
            }
            at = last.parent;
        };
        heirs.extend(line.drain(..).map(|pid| (pid, heir)));
        let Some(t) = heir.and_then(|heir| all.get_mut(&heir)) else {
            continue;
        };
        let is_child = heir == Some(child.parent);
        let heir = account(t);
        // Not with the faults of whom it has collected since that reading: they are
        // still due.
        let faults = child.faults + child.raw.faults;
        // Without any there is no telling whether it was collected.
        if faults > 0 {
            let own = Tally {
                faults,
                ..child.raw
            };
            heir.inherit(own, is_child, sample);
        }
        if let Some(due) = &child.due {
            let rest = due.children.plus(due.others).missing(child.grown);
            heir.inherit(rest, false, sample);
        }
        if heir.read_in == sample {
            let own = heir.own();
            changed(t, own);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A process as it is. Reads and writes are kept apart by a factor of two, so that
    /// mixing them up shows.
    struct Real {
        start: u64,
        parent: i32,
        did: u64,
        faults: u64,
        /// Disk use and faults of the children it has collected.
        got: (u64, u64),
        disowns: bool,
        refuses: bool,
    }

    #[derive(Default)]
    struct Row {
        io: Account,
        shows: u64,
        /// The same as of the sample before.
        showed: u64,
        seen: u64,
    }

    fn show(row: &mut Row, own: Flow) {
        assert_eq!(own.written, own.read * 2);
        row.shows = own.read;
    }

    /// A kernel, and a collector that watches it the way the real one does.
    struct Machine {
        real: BTreeMap<i32, Real>,
        rows: Map<i32, Row>,
        /// Whose pid went to somebody else.
        former: Map<i32, Account>,
        clock: u64,
        sample: u64,
        /// What the rows of those that are gone showed last.
        gone: u64,
        /// What those had done that were not collected by who was last seen as the parent.
        lost: u64,
    }

    impl Machine {
        /// With an init, which is process 1.
        fn new() -> Self {
            let mut m = Machine {
                real: BTreeMap::new(),
                rows: Map::default(),
                former: Map::default(),
                clock: 0,
                sample: 0,
                gone: 0,
                lost: 0,
            };
            m.start(1, 0);
            m
        }
        fn start(&mut self, pid: i32, parent: i32) -> &mut Real {
            self.clock += 1;
            let real = Real {
                start: self.clock,
                parent,
                did: 0,
                faults: 100,
                got: (0, 0),
                disowns: false,
                refuses: false,
            };
            assert!(self.real.insert(pid, real).is_none());
            self.real.get_mut(&pid).unwrap()
        }
        fn does(&mut self, pid: i32, n: u64) {
            let p = self.real.get_mut(&pid).unwrap();
            (p.did, p.faults) = (p.did + n, p.faults + 1);
        }
        fn end(&mut self, pid: i32) {
            let p = self.real.remove(&pid).unwrap();
            for orphan in self.real.values_mut().filter(|o| o.parent == pid) {
                orphan.parent = 1;
            }
            let parent = self.real.get_mut(&p.parent).unwrap();
            let seen = self.rows.get(&pid).map(|r| r.io.parent);
            if parent.disowns || seen.is_some_and(|seen| seen != p.parent) {
                self.lost += p.did + p.got.0;
            }
            if !parent.disowns {
                parent.got.0 += p.did + p.got.0;
                parent.got.1 += p.faults + p.got.1;
            }
        }
        /// Reads what tells whether one process has been idle. That is all if it has.
        fn glance(&mut self, pid: i32) {
            let p = &self.real[&pid];
            let same = |row: &Row| row.io.start_us == p.start;
            if !self.rows.get(&pid).is_some_and(same) {
                let row = Row {
                    io: Account::new(p.start),
                    ..Row::default()
                };
                if let Some(old) = self.rows.insert(pid, row) {
                    self.gone += old.shows;
                    self.former.insert(pid, old.io);
                }
            }
            let row = self.rows.get_mut(&pid).unwrap();
            (row.io.parent, row.io.faults) = (p.parent, p.faults);
            row.seen = self.sample;
        }
        /// Reads one process. `meanwhile` happens between its two files.
        fn look(&mut self, pid: i32, meanwhile: impl FnOnce(&mut Self)) {
            self.glance(pid);
            let faults = self.real[&pid].got.1;
            meanwhile(self);
            let (p, row) = (&self.real[&pid], self.rows.get_mut(&pid).unwrap());
            if !p.refuses {
                let n = p.did + p.got.0;
                let disk = Flow {
                    read: n,
                    written: n * 2,
                };
                let own = row.io.read(Tally { disk, faults }, self.sample);
                show(row, own);
            }
        }
        /// Lists one process without reading it, as it has been idle.
        fn pass(&mut self, pid: i32) {
            self.rows.get_mut(&pid).unwrap().seen = self.sample;
        }
        fn begin(&mut self) {
            self.sample += 1;
            for row in self.rows.values_mut() {
                row.showed = row.shows;
            }
        }
        fn finish(&mut self) {
            let mut gone = std::mem::take(&mut self.former);
            self.rows.retain(|pid, r| {
                let here = r.seen == self.sample;
                if !here {
                    self.gone += r.shows;
                    gone.insert(*pid, std::mem::take(&mut r.io));
                }
                here
            });
            settle(&mut self.rows, &gone, self.sample, |r| &mut r.io, show);
            assert!(self.rows.values().all(|r| r.shows >= r.showed), "it shrank");
        }
        /// Everybody in the order of their pids, as in /proc.
        fn sample(&mut self) {
            self.begin();
            for pid in self.real.keys().copied().collect::<Vec<_>>() {
                self.look(pid, |_| ());
            }
            self.finish();
        }
        /// What a process shows beyond what it did.
        fn extra(&self, pid: i32) -> i64 {
            self.rows[&pid].shows as i64 - self.real[&pid].did as i64
        }
    }

    /// A shell under init, and what it has started. Everybody was seen once.
    fn shell(children: &[(i32, i32, u64)]) -> Machine {
        let mut m = Machine::new();
        m.start(20, 1).did = 7;
        for &(pid, parent, did) in children {
            m.start(pid, parent).did = did;
        }
        m.sample();
        m
    }

    #[test]
    fn what_a_child_was_seen_to_do_is_not_shown_again_on_its_parent() {
        let mut m = shell(&[(30, 20, 500)]);
        m.does(20, 3);
        m.end(30);
        m.sample();
        assert_eq!(m.extra(20), 0);
        // What nobody saw stays with the parent: of one child the end, of another all.
        m.start(31, 20).did = 50;
        m.sample();
        m.does(31, 20);
        m.end(31);
        m.sample();
        assert_eq!(m.extra(20), 20);
        m.start(32, 20).did = 100;
        m.end(32);
        m.sample();
        assert_eq!(m.extra(20), 120);
    }

    #[test]
    fn a_parent_can_be_read_before_it_collects_or_long_after() {
        // Long after, as it has been idle.
        let mut m = shell(&[(30, 20, 500)]);
        m.end(30);
        for _ in 0..2 {
            m.begin();
            m.pass(20);
            m.look(1, |_| ());
            m.finish();
        }
        m.sample();
        assert_eq!(m.extra(20), 0);
        // Just before, while it does something itself.
        for own in [0, 300, 900] {
            let mut m = shell(&[(30, 20, 500)]);
            m.begin();
            m.does(20, own);
            m.look(1, |_| ());
            m.look(20, |_| ());
            m.end(30);
            m.finish();
            m.does(20, own);
            m.sample();
            assert_eq!(m.extra(20), 0, "{own}");
        }
        // Of two children, one before and one after; or while it is being read.
        for (first, second) in [(500, 80), (80, 500)] {
            for meanwhile in [false, true] {
                let mut m = shell(&[(30, 20, first), (31, 20, second)]);
                m.begin();
                if !meanwhile {
                    m.end(30);
                }
                m.look(1, |_| ());
                m.look(20, |m| {
                    if meanwhile {
                        m.end(30)
                    }
                });
                m.end(31);
                m.finish();
                assert_eq!(m.extra(20), 0);
                m.sample();
                assert_eq!(m.extra(20), 0);
            }
        }
    }

    /// The leftover: a process and its parent end in one sample, the parent first, under
    /// an ancestor that is busy itself and collects others. What went to init is then
    /// taken off the ancestor, but only once, and no more than was lost.
    #[test]
    fn an_orphan_can_hide_as_much_of_a_busy_ancestor_and_no_more() {
        // What it hides at first, and for good.
        let cases = [(1000, 1, [500, 500]), (1000, 0, [500, 0]), (100, 1, [0, 0])];
        for (own, others, hides) in cases {
            let mut m = shell(&[(30, 20, 5), (40, 30, 500)]);
            m.end(30);
            m.end(40);
            for pid in 50..55 {
                let hides = hides[usize::from(pid > 50)];
                m.does(20, own);
                if others > 0 {
                    // Gone before anybody could see it.
                    m.start(pid, 20);
                    m.end(pid);
                }
                m.sample();
                let extra = (m.extra(1), m.extra(20));
                assert_eq!(extra, (500, -hides), "{own} {others}");
            }
        }
    }

    /// It can say so with SA_NOCLDWAIT, which does not show anywhere.
    #[test]
    fn who_does_not_collect_its_children_keeps_its_own_use() {
        let mut m = shell(&[]);
        m.real.get_mut(&20).unwrap().disowns = true;
        for pid in 30..60 {
            m.start(pid, 20).did = 400;
            m.does(20, 40);
            m.sample();
            assert_eq!(m.extra(20), 0);
            m.does(20, 40);
            m.end(pid);
            m.sample();
            assert_eq!(m.extra(20), 0);
        }
        // What is less than the parent's own is in doubt until the next reading.
        m.start(60, 20).did = 30;
        m.sample();
        m.end(60);
        m.does(20, 40);
        m.sample();
        assert_eq!(m.extra(20), -30);
        m.does(20, 40);
        m.sample();
        assert_eq!(m.extra(20), 0);
    }

    /// As one can be that shares its memory with the parent (CLONE_VM).
    #[test]
    fn a_child_without_page_faults_is_not_taken_for_collected() {
        for disowns in [true, false] {
            let mut m = shell(&[(30, 20, 300)]);
            m.real.get_mut(&20).unwrap().disowns = disowns;
            m.real.get_mut(&30).unwrap().faults = 0;
            m.sample();
            m.end(30);
            for _ in 0..3 {
                m.does(20, 1000);
                m.sample();
                assert_eq!(m.extra(20), if disowns { 0 } else { 300 });
            }
        }
    }

    #[test]
    fn grandchildren_come_with_the_child_that_collected_them() {
        // One after the other.
        let mut m = shell(&[(30, 20, 1), (40, 30, 500)]);
        m.end(40);
        m.sample();
        assert_eq!((m.extra(20), m.extra(30)), (0, 0));
        m.end(30);
        m.sample();
        assert_eq!(m.extra(20), 0);
        // The child before it was read again, and both between two samples. The same if
        // nobody may read what the child did.
        for refuses in [false, true] {
            for at_once in [false, true] {
                let mut m = shell(&[]);
                m.start(30, 20).refuses = refuses;
                m.start(40, 30).did = 500;
                m.sample();
                m.end(40);
                if !at_once {
                    m.begin();
                    m.look(1, |_| ());
                    m.look(20, |_| ());
                    m.pass(30);
                    m.finish();
                }
                m.end(30);
                m.sample();
                assert_eq!(m.extra(20), 0, "{refuses} {at_once}");
            }
        }
    }

    #[test]
    fn an_orphan_is_charged_to_whoever_took_it_in() {
        let mut m = shell(&[(30, 20, 100), (40, 30, 500)]);
        m.end(30);
        m.sample();
        m.end(40);
        m.does(20, 10);
        m.sample();
        assert_eq!((m.extra(1), m.extra(20)), (0, 0));
        // Both between two samples: there is no telling that init has it now, so it is
        // shown there again. But nothing of it is taken off the shell.
        let mut m = shell(&[(30, 20, 60), (40, 30, 500)]);
        m.end(30);
        m.end(40);
        for _ in 0..3 {
            m.does(20, 100);
            m.sample();
            assert_eq!((m.extra(1), m.extra(20)), (500, 0));
        }
    }

    /// The child is read, ends, and is in what its parent reads, all in one sample.
    #[test]
    fn a_child_with_a_lower_pid_can_show_twice_but_hides_nothing() {
        let mut m = shell(&[(10, 20, 400)]);
        m.begin();
        m.look(1, |_| ());
        m.look(10, |_| ());
        m.does(20, 10);
        m.end(10);
        m.look(20, |_| ());
        m.finish();
        assert_eq!(m.extra(20), 400);
        for _ in 0..3 {
            m.does(20, 10);
            m.sample();
            assert_eq!(m.extra(20), 400);
        }
    }

    #[test]
    fn a_reused_pid_is_somebody_else() {
        // The child's: the old one is gone, though the pid is not.
        let mut m = shell(&[(30, 20, 500)]);
        m.end(30);
        m.start(30, 20).did = 3;
        m.sample();
        assert_eq!((m.extra(20), m.extra(30)), (0, 0));
        // The parent's: whoever has it now is younger than the child was.
        let mut m = shell(&[(30, 20, 5), (40, 30, 500)]);
        m.end(40);
        m.end(30);
        m.start(30, 20).did = 600;
        m.sample();
        assert_eq!((m.extra(20), m.extra(30)), (0, 0));
    }

    #[test]
    fn a_parent_that_could_not_be_read_for_a_while_is_no_different() {
        let mut m = shell(&[(30, 20, 400), (31, 20, 100)]);
        for refuses in [true, false] {
            m.real.get_mut(&20).unwrap().refuses = refuses;
            m.end(if refuses { 30 } else { 31 });
            m.sample();
        }
        assert_eq!(m.extra(20), 0);
        // Not once before either.
        let mut m = shell(&[]);
        m.start(30, 20).refuses = true;
        m.start(40, 30).did = 500;
        m.sample();
        m.end(40);
        m.sample();
        m.real.get_mut(&30).unwrap().refuses = false;
        m.sample();
        assert_eq!(m.extra(30), 0);
    }

    /// Whatever happens in whatever order. If all children are collected by a parent that
    /// is still there, all adds up. If not, a process can show less than it did, as in
    /// the test of the orphan above, but that is rare, and never more than was lost.
    #[test]
    fn it_adds_up_over_many_lives() {
        const LIVES: u64 = 1500;
        let mut hiding = 0;
        for seed in 1..=LIVES {
            for orderly in [true, false] {
                let mut state = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(seed);
                let mut any = |n: usize| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 20) as usize % n
                };
                let (mut m, mut next, mut total) = (Machine::new(), 2, 0);
                let mut event = |m: &mut Machine| {
                    let pids: Vec<i32> = m.real.keys().copied().collect();
                    let pid = pids[any(pids.len())];
                    let is_parent = m.real.values().any(|p| p.parent == pid);
                    match any(5) {
                        0 | 1 => {
                            let n = any(1000) as u64;
                            m.does(pid, n);
                            total += n;
                        }
                        2 | 3 if pids.len() < 20 => {
                            m.start(next, pid).disowns = !orderly && any(5) == 0;
                            next += 1;
                        }
                        4 if pid != 1 && !(orderly && is_parent) => m.end(pid),
                        _ => {}
                    }
                    any(3) == 0
                };
                for _ in 0..60 {
                    m.begin();
                    for pid in m.real.keys().copied().collect::<Vec<_>>() {
                        let idle = event(&mut m);
                        if !m.real.contains_key(&pid) {
                            continue;
                        }
                        if idle && m.rows.contains_key(&pid) {
                            m.glance(pid);
                        } else {
                            // Who is being read is there until that is done.
                            m.look(pid, |m| {
                                let child = m.real.iter().find(|(_, c)| c.parent == pid);
                                let child = child.map(|(child, _)| *child);
                                let leaf = |c: &i32| !m.real.values().any(|p| p.parent == *c);
                                if let Some(child) = child.filter(leaf) {
                                    m.end(child);
                                }
                            });
                        }
                    }
                    m.finish();
                }
                for _ in 0..2 {
                    m.sample();
                }
                let hidden: i64 = m.real.keys().map(|pid| -m.extra(*pid).min(0)).sum();
                hiding += u64::from(hidden > 0);
                assert!(hidden as u64 <= m.lost, "{hidden} hidden, seed {seed}");
                assert!(!orderly || hidden == 0, "{hidden} hidden, seed {seed}");
                let shown = m.gone + m.rows.values().map(|r| r.shows).sum::<u64>();
                assert!(
                    !orderly || shown == total,
                    "{shown} of {total}, seed {seed}"
                );
            }
        }
        assert!(hiding <= LIVES / 500, "{hiding} hide something");
    }
}
