//! What graphs are made from.

use std::collections::VecDeque;

/// One value for every update, oldest first.
#[derive(Clone, Default, Debug)]
pub struct Past {
    values: VecDeque<f64>,
    most: usize,
}

impl Past {
    /// Keeps as many values as that.
    pub fn new(most: usize) -> Self {
        Past {
            values: VecDeque::new(),
            most,
        }
    }

    pub fn push(&mut self, value: f64) {
        if self.values.len() >= self.most.max(1) {
            self.values.pop_front();
        }
        self.values.push_back(value);
    }

    pub fn last(&self) -> Option<f64> {
        self.values.back().copied()
    }

    /// The average of the last few.
    pub fn average(&self, of: usize) -> Option<f64> {
        let n = of.min(self.values.len());
        let sum: f64 = self.values.iter().rev().take(n).sum();
        (n > 0).then_some(sum / n as f64)
    }

    /// Two neighbouring values, counted from the end: the last two are 0. They are each
    /// in only one pair, or else `apart` is not set.
    pub fn pair(&self, at: usize, apart: bool) -> Option<(f64, f64)> {
        let back = at * if apart { 2 } else { 1 };
        let second = self.values.len().checked_sub(back + 1)?;
        let first = second.checked_sub(1).map(|i| self.values[i]);
        Some((first.unwrap_or(0.0), self.values[second]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_newest_are_kept_and_they_come_in_pairs() {
        let mut p = Past::new(5);
        assert_eq!(
            (p.last(), p.pair(0, true), p.average(5)),
            (None, None, None)
        );
        for n in 1..=7 {
            p.push(n.into());
        }
        assert_eq!(p.last(), Some(7.0));
        assert_eq!(p.average(3), Some(6.0));
        assert_eq!(p.average(100), Some(5.0));
        let pairs = |apart| (0..9).map_while(|i| p.pair(i, apart)).collect::<Vec<_>>();
        assert_eq!(pairs(true), [(6.0, 7.0), (4.0, 5.0), (0.0, 3.0)]);
        assert_eq!(pairs(false)[..2], [(6.0, 7.0), (5.0, 6.0)]);
    }
}
