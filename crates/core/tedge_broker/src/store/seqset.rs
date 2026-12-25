//! A set of sequence numbers, kept as ranges
//!
//! The sequences a stream no longer holds are mostly next to each other: every
//! value of a key but its last, every acknowledged message. As ranges, the set
//! takes memory for the messages that are left, not for those that are gone.

use std::collections::BTreeMap;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct SeqSet {
    /// First sequence of a range → its last one; ranges neither overlap nor touch
    ranges: BTreeMap<u64, u64>,
}

impl SeqSet {
    /// The last sequence of the range that `seq` is in
    pub fn run_end(&self, seq: u64) -> Option<u64> {
        let (_, last) = self.ranges.range(..=seq).next_back()?;
        (*last >= seq).then_some(*last)
    }

    /// The first sequence of the range that `seq` is in
    pub fn run_start(&self, seq: u64) -> Option<u64> {
        let (first, last) = self.ranges.range(..=seq).next_back()?;
        (*last >= seq).then_some(*first)
    }

    pub fn contains(&self, seq: u64) -> bool {
        self.run_end(seq).is_some()
    }

    pub fn insert(&mut self, seq: u64) {
        self.insert_range(seq, seq);
    }

    /// Adds `first` to `last`, both included
    pub fn insert_range(&mut self, mut first: u64, mut last: u64) {
        if first > last {
            return;
        }
        // Joined with every range it overlaps or touches
        while let Some((start, end)) = self
            .ranges
            .range(..=last.saturating_add(1))
            .next_back()
            .map(|(s, e)| (*s, *e))
        {
            if end.saturating_add(1) < first {
                break;
            }
            self.ranges.remove(&start);
            first = first.min(start);
            last = last.max(end);
        }
        self.ranges.insert(first, last);
    }

    /// Removes `first` to `last`, both included
    pub fn remove_range(&mut self, first: u64, last: u64) {
        while let Some((start, end)) = self
            .ranges
            .range(..=last)
            .next_back()
            .map(|(s, e)| (*s, *e))
        {
            if end < first {
                break;
            }
            self.ranges.remove(&start);
            if end > last {
                self.ranges.insert(last + 1, end);
            }
            if start < first {
                self.ranges.insert(start, first - 1);
                break;
            }
        }
    }

    /// How many there are from `first` to `last`, both included
    pub fn count(&self, first: u64, last: u64) -> u64 {
        if first > last {
            return 0;
        }
        let before = self
            .ranges
            .range(..first)
            .next_back()
            .map_or(0, |(_, end)| match *end >= first {
                true => (*end).min(last) - first + 1,
                false => 0,
            });
        let within: u64 = self
            .ranges
            .range(first..=last)
            .map(|(start, end)| (*end).min(last) - start + 1)
            .sum();
        before + within
    }

    /// The sequences from `first` on, in order
    pub fn iter_from(&self, first: u64) -> impl Iterator<Item = u64> + '_ {
        let from = self
            .ranges
            .range(..=first)
            .next_back()
            .filter(|(_, end)| **end >= first)
            .map_or(first, |(start, _)| *start);
        self.ranges
            .range(from..)
            .flat_map(move |(start, end)| (*start).max(first)..=*end)
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn clear(&mut self) {
        self.ranges.clear();
    }

    #[cfg(test)]
    pub fn ranges(&self) -> usize {
        self.ranges.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn behaves_as_a_set_of_every_sequence() {
        let mut rng = fastrand::Rng::with_seed(7);
        let (mut ranges, mut model) = (SeqSet::default(), BTreeSet::new());
        for _ in 0..5_000 {
            let a = rng.u64(1..120);
            let b = a + rng.u64(0..8);
            match rng.u8(0..4) {
                0 | 1 => {
                    ranges.insert(a);
                    model.insert(a);
                }
                2 => {
                    ranges.insert_range(a, b);
                    model.extend(a..=b);
                }
                _ => {
                    ranges.remove_range(a, b);
                    model.retain(|s| *s < a || *s > b);
                }
            }
            assert_eq!(ranges.contains(a), model.contains(&a));
            assert_eq!(ranges.count(a, b), model.range(a..=b).count() as u64);
            assert_eq!(
                ranges.iter_from(a).collect::<Vec<_>>(),
                model.range(a..).copied().collect::<Vec<_>>()
            );
        }
        let mut last = None;
        for (start, end) in &ranges.ranges {
            assert!(start <= end && last.is_none_or(|l| l + 1 < *start));
            last = Some(*end);
        }
    }

    #[test]
    fn reaches_the_largest_sequence() {
        let mut set = SeqSet::default();
        set.insert(u64::MAX);
        set.insert(u64::MAX - 1);
        assert_eq!(set.run_end(u64::MAX - 1), Some(u64::MAX));
        assert_eq!(set.count(1, u64::MAX), 2);
        set.remove_range(1, u64::MAX);
        assert_eq!(set, SeqSet::default());
    }
}
