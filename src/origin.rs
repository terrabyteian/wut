//! Whether the processes of a row are one program: from where, and for whom, they run.
//! Rows go by name, and two programs can have the same one.

use std::cmp::Reverse;
use std::sync::Arc;

use crate::fast::{Map, Set};
use crate::identity::printable;
use crate::model::Proc;

/// Processes with the same user and place.
#[derive(Clone, PartialEq, Debug)]
pub struct Origin {
    pub user: Arc<str>,
    /// `None` if the system does not tell.
    pub place: Option<String>,
    pub count: usize,
}

/// What would be stopped, if it is not all the same.
#[derive(Clone, PartialEq, Debug)]
pub struct Mix {
    pub users: usize,
    /// Those that are known.
    pub places: usize,
    /// Processes without a known place, beside others that have one.
    pub unknown: usize,
    /// By user, by place, or by both: by what there are several of.
    pub origins: Vec<Origin>,
}

impl Mix {
    /// Whether the origins differ in place.
    pub fn by_place(&self) -> bool {
        self.places > 1 || self.unknown > 0
    }
}

/// Whether programs in different places share the row, as far as is known.
pub fn is_mixed<'a>(procs: impl Iterator<Item = &'a Proc>) -> bool {
    let mut known = procs.map(|p| &p.identity.place).filter(|p| !p.is_empty());
    let first = known.next();
    known.any(|p| Some(p) != first)
}

/// How many users the row has. This is for every row of every refresh, and most have one:
/// only for others does it set memory aside.
pub fn users<'a>(procs: impl Iterator<Item = &'a Proc>) -> usize {
    let mut all = procs.map(|p| &p.identity.user);
    let Some(first) = all.next() else { return 0 };
    let others: Set<_> = all.filter(|&user| user != first).collect();
    1 + others.len()
}

/// `None` if they are all the same. `me`: who is asking.
pub fn mix(procs: &[&Proc], me: &str) -> Option<Mix> {
    let known = procs.iter().map(|p| &p.identity.place);
    let known = known.filter(|p| !p.is_empty());
    let unknown = match known.clone().count() {
        0 => 0,
        n => procs.len() - n,
    };
    let mut mix = Mix {
        users: users(procs.iter().copied()),
        places: known.collect::<Set<_>>().len(),
        unknown,
        origins: Vec::new(),
    };
    if mix.users < 2 && !mix.by_place() {
        return None;
    }
    let mut counts: Map<(&Arc<str>, &[u8]), usize> = Map::default();
    for id in procs.iter().map(|p| &p.identity) {
        let place = if mix.by_place() { &id.place[..] } else { &[] };
        *counts.entry((&id.user, place)).or_default() += 1;
    }
    let origins = counts.into_iter().map(|((user, place), count)| Origin {
        user: user.clone(),
        place: (!place.is_empty()).then(|| printable(place)),
        count,
    });
    mix.origins = origins.collect();
    // Not all of them may fit on the screen. One's own are what one would miss, and
    // what is not known should not go unnoticed.
    mix.origins.sort_by_cached_key(|o| {
        let (user, place) = (o.user.clone(), o.place.clone());
        let service = user.starts_with('_');
        let known = place.is_some();
        (*user != *me, known, Reverse(o.count), service, user, place)
    });
    Some(mix)
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::app::tests::proc;

    /// A process of `app` that this user runs from there.
    pub fn at(pid: i32, user: &str, place: &str) -> Proc {
        let mut p = proc(pid, "app", 0.0, 1);
        let id = Arc::get_mut(&mut p.identity).unwrap();
        (id.user, id.place) = (user.into(), place.into());
        p
    }

    /// The mark, the number of users, and what the question says.
    fn look(who: &[(&str, &str)]) -> (bool, usize, Option<Mix>) {
        let procs: Vec<_> = (5..).zip(who).map(|(i, (u, p))| at(i, u, p)).collect();
        let mix = mix(&procs.iter().collect::<Vec<_>>(), "me");
        (is_mixed(procs.iter()), users(procs.iter()), mix)
    }

    fn origin(count: usize, user: &str, place: Option<&str>) -> Origin {
        Origin {
            user: user.into(),
            place: place.map(str::to_string),
            count,
        }
    }

    #[test]
    fn different_places_are_marked_and_listed() {
        assert_eq!(look(&[]), (false, 0, None));
        assert_eq!(look(&[("me", "/a")]), (false, 1, None));
        assert_eq!(look(&[("me", "/a"), ("me", "/a")]), (false, 1, None));
        let (mark, users, mix) = look(&[("me", "/a"), ("me", "/b"), ("me", "/b")]);
        let mix = mix.unwrap();
        assert!(mark && mix.by_place());
        assert_eq!((users, mix.users, mix.places, mix.unknown), (1, 1, 2, 0));
        let want = [origin(2, "me", Some("/b")), origin(1, "me", Some("/a"))];
        assert_eq!(mix.origins, want);
    }

    /// Most services of macOS run once per user, and nginx has workers of another one.
    #[test]
    fn different_users_are_listed_but_not_marked() {
        let (mark, users, mix) = look(&[("root", "/a"), ("www", "/a"), ("www", "/a")]);
        let mix = mix.unwrap();
        assert!(!mark && !mix.by_place());
        assert_eq!((users, mix.users, mix.places, mix.unknown), (2, 2, 1, 0));
        assert_eq!(
            mix.origins,
            [origin(2, "www", None), origin(1, "root", None)]
        );
    }

    #[test]
    fn a_place_that_is_not_known_is_said_but_not_marked() {
        // Not even that, if there is nothing to hold it against.
        assert_eq!(look(&[("me", ""), ("me", "")]), (false, 1, None));
        let (mark, _, mix) = look(&[("me", "/a"), ("me", ""), ("me", "/a")]);
        let mix = mix.unwrap();
        assert!(!mark && mix.by_place());
        assert_eq!((mix.places, mix.unknown), (1, 1));
        let want = [origin(1, "me", None), origin(2, "me", Some("/a"))];
        assert_eq!(mix.origins, want);
        // It hides no difference between the others.
        let (mark, _, mix) = look(&[("me", ""), ("me", "/a"), ("me", "/b")]);
        assert!(mark && mix.unwrap().origins.len() == 3);
    }

    /// The first ones are on the screen, however small that is.
    #[test]
    fn those_that_matter_most_come_first() {
        let users = ["_a", "_b", "_b", "eve", "me", "root"].map(|u| (u, "/a"));
        let mix = look(&users).2.unwrap();
        let order: Vec<_> = mix.origins.iter().map(|o| &*o.user).collect();
        assert_eq!(order, ["me", "_b", "eve", "root", "_a"]);
    }
}
