//! Which subjects a stream holds messages on, and where the newest are
//!
//! Limits remove messages without telling, so an entry may be out of date:
//! it is checked against the store before it is used.

use super::api::subject_matches;
use crate::store::StoreError;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use std::collections::HashMap;
use std::collections::VecDeque;

/// A copy: what a message's subject is a slice of is much larger
type Subject = Box<[u8]>;

#[derive(Default)]
pub(super) struct SubjectIndex {
    /// Every subject with a message in the store → a sequence that none of
    /// its messages is beyond: that of its newest message, unless that one
    /// was removed
    last: HashMap<Subject, u64>,
    /// The sequences of every subject, oldest first, if they are needed
    all: Option<HashMap<Subject, VecDeque<u64>>>,
    /// Entries after the last pruning
    pruned_at: usize,
}

/// The subjects that match some filters
enum Matching<'a> {
    /// None, so there are no such messages
    None,
    /// All, so every message is on one of them
    All,
    Some(Vec<(&'a Subject, u64)>),
}

impl SubjectIndex {
    /// `all` keeps every sequence of every subject, not only the newest
    pub fn new(all: bool) -> Self {
        SubjectIndex {
            all: all.then(HashMap::new),
            ..SubjectIndex::default()
        }
    }

    /// Starts or stops keeping every sequence
    pub fn track_all(&mut self, on: bool, store: &mut StreamStore) -> Result<(), StoreError> {
        if on == self.all.is_some() {
            return Ok(());
        }
        let mut index = SubjectIndex::new(on);
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
            index.add(&msg.subject, seq);
        }
        *self = index;
        Ok(())
    }

    /// The newest message is on `subject`
    pub fn add(&mut self, subject: &[u8], seq: u64) {
        match self.last.get_mut(subject) {
            Some(last) => *last = seq,
            None => {
                self.last.insert(subject.into(), seq);
            }
        }
        if let Some(all) = &mut self.all {
            match all.get_mut(subject) {
                Some(seqs) => seqs.push_back(seq),
                None => {
                    all.insert(subject.into(), VecDeque::from([seq]));
                }
            }
        }
    }

    /// Entries held in memory, including those that are out of date
    pub fn entries(&self) -> usize {
        self.last.len() + self.all.as_ref().map_or(0, HashMap::len)
    }

    /// Subjects with a message in the store, except those whose newest one
    /// was deleted
    pub fn count(&self, store: &StreamStore) -> usize {
        self.last.values().filter(|s| store.contains(**s)).count()
    }

    /// Forgets the subjects without messages, once the entries have doubled
    /// since the last time: the cost per message stays constant, and a stream
    /// of ever new subjects (a command id in the topic) does not grow the
    /// index without bound
    pub fn prune_if_grown(&mut self, store: &mut StreamStore) -> Result<(), StoreError> {
        if self.entries() <= 2 * self.pruned_at + 1024 {
            return Ok(());
        }
        let first = store.state().first_seq;
        self.last.retain(|_, seq| *seq >= first);
        let deleted = self.last.len() - self.count(store);
        // To tell whether a subject whose newest message was deleted has older
        // ones, the store is read; not before that is worth it
        if self.all.is_some() || deleted as u64 > store.state().msgs / 4 + 256 {
            self.refresh(store, |_| true)?;
        }
        self.pruned();
        Ok(())
    }

    /// Forgets the subjects without messages, after a purge
    pub fn prune(&mut self, store: &mut StreamStore) -> Result<(), StoreError> {
        self.refresh(store, |_| true)?;
        self.pruned();
        Ok(())
    }

    fn pruned(&mut self) {
        if self.last.capacity() > 4 * self.last.len() {
            self.last.shrink_to_fit();
        }
        if let Some(all) = &mut self.all {
            if all.capacity() > 4 * all.len() {
                all.shrink_to_fit();
            }
        }
        self.pruned_at = self.entries();
    }

    /// Brings the entries up to date whose subject is `wanted`
    fn refresh(
        &mut self,
        store: &mut StreamStore,
        wanted: impl Fn(&[u8]) -> bool,
    ) -> Result<(), StoreError> {
        if let Some(all) = &mut self.all {
            all.retain(|subject, seqs| {
                if wanted(subject) {
                    seqs.retain(|s| store.contains(*s));
                }
                !seqs.is_empty()
            });
            self.last.retain(|subject, last| match all.get(subject) {
                Some(seqs) => {
                    *last = seqs.back().copied().unwrap_or(*last);
                    true
                }
                None => false,
            });
            return Ok(());
        }
        let first = store.state().first_seq;
        self.last
            .retain(|subject, seq| *seq >= first || !wanted(subject));
        let mut stale: HashMap<&[u8], u64> = HashMap::new();
        let mut end = 0;
        for (subject, seq) in &self.last {
            if !store.contains(*seq) && wanted(subject) {
                stale.insert(subject, 0);
                end = end.max(*seq);
            }
        }
        if stale.is_empty() {
            return Ok(());
        }
        // One pass for all of them
        let mut seq = first;
        while let Some(msg) = store.next_from(seq)? {
            if msg.seq > end {
                break;
            }
            if let Some(last) = stale.get_mut(&msg.subject[..]) {
                *last = msg.seq;
            }
            seq = msg.seq + 1;
        }
        let found: Vec<(Subject, u64)> = stale
            .into_iter()
            .map(|(subject, seq)| (subject.into(), seq))
            .collect();
        for (subject, seq) in found {
            if seq == 0 {
                self.last.remove(&subject);
            } else {
                self.last.insert(subject, seq);
            }
        }
        Ok(())
    }

    fn matching<F: AsRef<[u8]>>(&self, filters: &[F]) -> Matching<'_> {
        let found: Vec<(&Subject, u64)> = match filters {
            // Looked up rather than looked for
            [filter] if !is_wildcard(filter.as_ref()) => self
                .last
                .get_key_value(filter.as_ref())
                .map(|(subject, seq)| (subject, *seq))
                .into_iter()
                .collect(),
            _ => self
                .last
                .iter()
                .filter(|(subject, _)| matches_any(filters, subject))
                .map(|(subject, seq)| (subject, *seq))
                .collect(),
        };
        match found.len() {
            0 => Matching::None,
            n if n == self.last.len() => Matching::All,
            _ => Matching::Some(found),
        }
    }

    /// How many messages from `from` on match one of `filters`, or how many
    /// there are if there are none. Reads the messages only if it has to.
    pub fn count_matching<F: AsRef<[u8]>>(
        &self,
        store: &mut StreamStore,
        filters: &[F],
        from: u64,
    ) -> Result<u64, StoreError> {
        if filters.is_empty() {
            return Ok(store.count_from(from));
        }
        match (self.matching(filters), &self.all) {
            (Matching::None, _) => return Ok(0),
            (Matching::All, _) => return Ok(store.count_from(from)),
            (Matching::Some(subjects), Some(all)) => {
                return Ok(subjects
                    .into_iter()
                    .filter_map(|(subject, _)| all.get(subject))
                    .flat_map(|seqs| seqs.range(seqs.partition_point(|s| *s < from)..))
                    .filter(|s| store.contains(**s))
                    .count() as u64);
            }
            (Matching::Some(_), None) => {}
        }
        let mut count = 0;
        let mut seq = from;
        while let Some(msg) = store.next_from(seq)? {
            seq = msg.seq + 1;
            count += u64::from(matches_any(filters, &msg.subject));
        }
        Ok(count)
    }

    /// The newest message on a subject that matches one of `filters`
    pub fn last_matching<F: AsRef<[u8]>>(
        &mut self,
        store: &mut StreamStore,
        filters: &[F],
    ) -> Result<Option<StoredMessage>, StoreError> {
        let mut seq = match self.matching(filters) {
            Matching::None => return Ok(None),
            Matching::All => store.state().last_seq,
            Matching::Some(subjects) => subjects.iter().map(|(_, seq)| *seq).max().unwrap_or(0),
        };
        // No message that matches is beyond it, but it may have been removed
        let found = loop {
            match store.prev_from(seq)? {
                Some(msg) if matches_any(filters, &msg.subject) => break Some(msg),
                Some(msg) => seq = msg.seq - 1,
                None => break None,
            }
        };
        if let [filter] = filters {
            let subject = filter.as_ref();
            if !is_wildcard(subject) {
                // Not to look for it again
                match &found {
                    Some(msg) => self.last.insert(subject.into(), msg.seq),
                    None => self.last.remove(subject),
                };
            }
        }
        Ok(found)
    }

    /// The sequences of the newest message of each subject that matches one of
    /// `filters` (any, if there are none), in order; `None` if there are more
    /// than `limit`
    pub fn last_seqs<F: AsRef<[u8]>>(
        &mut self,
        store: &mut StreamStore,
        filters: &[F],
        limit: usize,
    ) -> Result<Option<Vec<u64>>, StoreError> {
        let wanted = |subject: &[u8]| filters.is_empty() || matches_any(filters, subject);
        self.refresh(store, wanted)?;
        let mut seqs: Vec<u64> = self
            .last
            .iter()
            .filter(|(subject, _)| wanted(subject))
            .map(|(_, seq)| *seq)
            .collect();
        if seqs.len() > limit {
            return Ok(None);
        }
        seqs.sort_unstable();
        Ok(Some(seqs))
    }

    /// Stored messages on exactly this subject, if every sequence is kept
    pub fn stored_on(&mut self, store: &StreamStore, subject: &[u8]) -> usize {
        match self.all.as_mut().and_then(|all| all.get_mut(subject)) {
            Some(seqs) => {
                seqs.retain(|s| store.contains(*s));
                seqs.len()
            }
            None => 0,
        }
    }

    /// Takes out the oldest messages on `subject` beyond the newest `keep`,
    /// for the caller to delete
    pub fn trim(&mut self, store: &StreamStore, subject: &[u8], keep: usize) -> Vec<u64> {
        let Some(seqs) = self.all.as_mut().and_then(|all| all.get_mut(subject)) else {
            return Vec::new();
        };
        if seqs.len() <= keep {
            return Vec::new();
        }
        seqs.retain(|s| store.contains(*s));
        seqs.drain(..seqs.len().saturating_sub(keep)).collect()
    }

    pub fn subjects(&self) -> Vec<Subject> {
        self.last.keys().cloned().collect()
    }

    /// Whether every message is on a subject that `filter` matches, or none
    /// is; `None` if only some are
    pub fn all_or_none(&self, filter: &[u8]) -> Option<bool> {
        match self.matching(&[filter]) {
            Matching::None => Some(false),
            Matching::All => Some(true),
            Matching::Some(_) => None,
        }
    }
}

fn is_wildcard(filter: &[u8]) -> bool {
    filter.split(|b| *b == b'.').any(|t| t == b"*" || t == b">")
}

fn matches_any<F: AsRef<[u8]>>(filters: &[F], subject: &[u8]) -> bool {
    filters.iter().any(|f| subject_matches(f.as_ref(), subject))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StoreConfig;
    use crate::store::SyncPolicy;
    use camino::Utf8Path;
    use pretty_assertions::assert_eq;

    /// Every answer is what reading all the messages gives, whatever was
    /// removed in between
    #[test]
    fn answers_as_reading_every_message_does() {
        const SUBJECTS: [&str; 5] = ["a.1", "a.2", "b.1", "b.2.x", "c"];
        const FILTERS: [&str; 8] = ["a.1", "a.*", "b.>", "c", "none", ">", "*.1", "b.2.x"];
        for all in [false, true] {
            let mut rng = fastrand::Rng::with_seed(3);
            let dir = tempfile::tempdir().unwrap();
            let config = StoreConfig {
                max_msgs: Some(40),
                segment_size: 512,
                sync: SyncPolicy::Never,
                ..StoreConfig::default()
            };
            let mut store =
                StreamStore::open(Utf8Path::from_path(dir.path()).unwrap(), config).unwrap();
            let mut index = SubjectIndex::new(all);
            for _ in 0..3_000 {
                match rng.u8(0..12) {
                    0..=6 => {
                        let subject = SUBJECTS[rng.usize(..SUBJECTS.len())].as_bytes();
                        let seq = store.append(subject, None, b"x", 0).unwrap();
                        index.add(subject, seq);
                    }
                    7..=9 => {
                        let state = store.state();
                        store
                            .delete(rng.u64(state.first_seq..=state.last_seq + 1))
                            .unwrap();
                    }
                    10 => index.prune(&mut store).unwrap(),
                    _ => {
                        index.pruned_at = 0;
                        index.prune_if_grown(&mut store).unwrap();
                    }
                }
                let mut stored = Vec::new();
                let mut seq = 0;
                while let Some(msg) = store.next_from(seq + 1).unwrap() {
                    seq = msg.seq;
                    stored.push((seq, String::from_utf8(msg.subject.to_vec()).unwrap()));
                }
                let filter = FILTERS[rng.usize(..FILTERS.len())];
                let from = rng.u64(0..=store.state().last_seq + 1);
                let matching: Vec<_> = stored
                    .iter()
                    .filter(|(_, s)| subject_matches(filter.as_bytes(), s.as_bytes()))
                    .collect();
                assert_eq!(
                    index.count_matching(&mut store, &[filter], from).unwrap(),
                    matching.iter().filter(|(s, _)| *s >= from).count() as u64
                );
                let last = index.last_matching(&mut store, &[filter]).unwrap();
                assert_eq!(last.map(|m| m.seq), matching.last().map(|(s, _)| *s));
                if rng.bool() {
                    let newest: HashMap<&str, u64> =
                        matching.iter().map(|(seq, s)| (s.as_str(), *seq)).collect();
                    let mut newest: Vec<u64> = newest.into_values().collect();
                    newest.sort_unstable();
                    let found = index.last_seqs(&mut store, &[filter], 100).unwrap();
                    assert_eq!(found, Some(newest));
                }
            }
        }
    }
}
