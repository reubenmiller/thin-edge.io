//! Retained MQTT messages: in memory, and with persistence in a [Journal]
//!
//! Setting a retained message appends a record (NATS subject → QoS,
//! MQTT 5 properties and payload) and deletes the record it replaces; clearing one deletes its
//! record. The publisher's PUBACK waits until these writes are committed.
//!
//! The journal keeps the log compact (see [super::journal]).
//!
//! There can be any number of retained messages, and a client that subscribes
//! gets all that match. They are not queued for it, but read with a [Cursor]
//! as it takes them.

use super::journal::get_optional;
use super::journal::put_optional;
use super::journal::Extra;
use super::journal::Journal;
use crate::jetstream::api::subject_matches;
use crate::server::hides_dollar;
use crate::store::StoreError;
use bytes::Buf;
use bytes::Bytes;
use camino::Utf8Path;
use std::collections::BTreeMap;
use std::ops::Bound;
use std::sync::Arc;
use tracing::debug;

#[derive(Clone)]
pub(crate) struct Retained {
    pub payload: Bytes,
    pub qos: u8,
    /// MQTT 5 properties (headers) and response topic (reply subject)
    pub extra: Option<Box<Extra>>,
    /// Id of its record in the log, or 0
    seq: u64,
    /// The [RetainedStore::version] that it came with
    version: u64,
}

#[derive(Default)]
pub(crate) struct RetainedStore {
    log: Option<Arc<Journal>>,
    /// NATS subject → message
    messages: BTreeMap<Bytes, Retained>,
    /// Counts the changes to the messages
    version: u64,
}

/// How far a client is with the retained messages for one of its filters
pub(crate) struct Cursor {
    /// The MQTT topic filter
    pub filter: Bytes,
    /// The subjects it maps to, without those that are done
    subjects: Vec<Bytes>,
    /// The last message read for the first of them
    last: Option<Bytes>,
    /// Messages that are newer are left out, as the client gets them anyway,
    /// after what was published on their topic before
    version: u64,
    /// Newer ones up to this have reached the client's queue, or were dropped
    settled: u64,
    /// The messages that the client may have missed when it started to read
    missed: usize,
}

/// What comes next for a [Cursor]
pub(crate) enum Next<'a> {
    Message(&'a Bytes, &'a Retained),
    /// One that changed: whether the client gets it anyway is known once it
    /// has taken what is queued for it now
    Changed,
    End,
}

impl RetainedStore {
    /// Opens the log in `dir` and loads the retained messages from it
    pub fn open(
        dir: &Utf8Path,
        recent: Option<&Utf8Path>,
        sync_always: bool,
    ) -> Result<RetainedStore, StoreError> {
        let (log, records) =
            Journal::open_records("retained MQTT messages", dir, recent, sync_always)?;
        let mut store = RetainedStore {
            log: Some(Arc::new(log)),
            ..RetainedStore::default()
        };
        for record in records {
            let Some(retained) = decode(record.seq, record.payload) else {
                store.remove_record(record.seq);
                continue;
            };
            // A crash between writing a record and deleting the one it
            // replaces leaves both: the newer one wins.
            let new = retained.seq;
            if let Some(old) = store.messages.insert(copied(&record.subject), retained) {
                store.supersede(old.seq, new);
            }
        }
        Ok(store)
    }

    /// The log, if the messages are persisted
    pub fn log(&self) -> Option<&Arc<Journal>> {
        self.log.as_ref()
    }

    /// Sets the retained message for a subject; an empty payload clears it.
    /// Setting it to what it is already, as services do with their status,
    /// writes nothing.
    pub fn set(&mut self, subject: Bytes, payload: Bytes, qos: u8, extra: Option<Box<Extra>>) {
        if payload.is_empty() {
            return self.remove(&subject);
        }
        let old = self.messages.get(&subject);
        // One that could not be saved is not kept from being saved now
        let saved = |old: &Retained| old.seq != 0 || self.log.is_none();
        if old.is_some_and(|old| {
            old.payload == payload && old.qos == qos && old.extra == extra && saved(old)
        }) {
            return;
        }
        let old = old.map(|old| old.seq);
        self.version += 1;
        let seq = self.append(&subject, qos, &payload, extra.as_deref());
        // Kept for long: not as a slice of the buffer it was received in
        let retained = Retained {
            payload: copied(&payload),
            qos,
            extra,
            seq,
            version: self.version,
        };
        match self.messages.get_mut(&subject) {
            Some(message) => *message = retained,
            None => {
                self.messages.insert(copied(&subject), retained);
            }
        }
        // Deleted after the new record is written, so a crash in between
        // keeps one of the two.
        if let Some(old) = old {
            self.supersede(old, seq);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Bytes, &Retained)> {
        self.messages.iter()
    }

    /// Starts to read the messages for an MQTT filter, given the subjects
    /// that it maps to: those that are there now. `missed` counts the
    /// messages that did not get to the client so far.
    pub fn cursor(&self, filter: Bytes, subjects: Vec<Bytes>, missed: usize) -> Cursor {
        Cursor {
            filter,
            subjects,
            last: None,
            version: self.version,
            settled: self.version,
            missed,
        }
    }

    /// Goes on reading for a client that was offline, and may not have got
    /// what changed meanwhile
    pub fn resume(&self, cursor: &mut Cursor, missed: usize) {
        cursor.version = self.version;
        cursor.missed = missed;
    }

    /// The next message for a cursor
    pub fn next(&self, cursor: &mut Cursor, missed: usize) -> Next<'_> {
        while let Some(filter) = cursor.subjects.first() {
            let prefix = literal_prefix(filter);
            let exact = prefix.len() == filter.len();
            let from = match &cursor.last {
                Some(last) => Bound::Excluded(&last[..]),
                None => Bound::Included(prefix),
            };
            let found = self
                .messages
                .range::<[u8], _>((from, Bound::Unbounded))
                .take_while(|(subject, _)| match exact {
                    true => *subject == filter,
                    false => subject.starts_with(prefix),
                })
                .find(|(subject, r)| {
                    // Left out, unless it may be one that the client missed
                    let left_out = r.version > cursor.version
                        && r.version <= cursor.settled
                        && missed == cursor.missed;
                    !left_out && subject_matches(filter, subject) && !hides_dollar(filter, subject)
                });
            if let Some((subject, r)) = found {
                if r.version > cursor.version.max(cursor.settled) {
                    cursor.settled = self.version;
                    return Next::Changed;
                }
                cursor.last = Some(subject.clone());
                return Next::Message(subject, r);
            }
            // The two subjects of `a/#` have no message in common
            cursor.subjects.remove(0);
            cursor.last = None;
        }
        Next::End
    }

    /// Removes the retained message of a subject, as an empty payload would
    pub fn remove(&mut self, subject: &[u8]) {
        if let Some(old) = self.messages.remove(subject) {
            self.remove_record(old.seq);
        }
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    fn append(&self, subject: &[u8], qos: u8, payload: &[u8], extra: Option<&Extra>) -> u64 {
        let Some(log) = &self.log else {
            return 0;
        };
        let mut record = Vec::with_capacity(1 + payload.len());
        match extra {
            Some(extra) => {
                record.push(qos | EXTENDED);
                put_optional(&mut record, extra.headers.as_deref());
                put_optional(&mut record, extra.reply.as_deref());
            }
            None => record.push(qos),
        }
        record.extend_from_slice(payload);
        match log.append_record(subject, &record) {
            Ok(seq) => seq,
            Err(e) => {
                debug!("Failed to save a retained MQTT message: {e}");
                0
            }
        }
    }

    fn supersede(&self, old: u64, new: u64) {
        if let Some(log) = &self.log {
            // Without a record of the new message, only the old one can go
            let result = match new {
                0 => log.remove(old),
                _ => log.supersede(old, new),
            };
            if let Err(e) = result {
                debug!("Failed to delete a retained MQTT message: {e}");
            }
        }
    }

    fn remove_record(&self, seq: u64) {
        if let Some(log) = &self.log {
            if let Err(e) = log.remove(seq) {
                debug!("Failed to delete a retained MQTT message: {e}");
            }
        }
    }
}

/// The part of a subject before its first wildcard
fn literal_prefix(subject: &[u8]) -> &[u8] {
    let mut end = 0;
    for token in subject.split(|b| *b == b'.') {
        if token == b"*" || token == b">" {
            return &subject[..end];
        }
        end += token.len() + 1;
    }
    subject
}

/// The same bytes in an allocation of their own
fn copied(bytes: &Bytes) -> Bytes {
    Bytes::copy_from_slice(bytes)
}

/// Set in the QoS byte of a record that holds headers and a reply subject
const EXTENDED: u8 = 0x80;

fn decode(seq: u64, mut record: Bytes) -> Option<Retained> {
    if !record.has_remaining() {
        return None;
    }
    let qos = record.get_u8();
    let extra = match qos & EXTENDED {
        0 => None,
        _ => Some(Box::new(Extra {
            headers: get_optional(&mut record)?,
            reply: get_optional(&mut record)?,
            sub_id: 0,
        })),
    };
    Some(Retained {
        payload: copied(&record),
        qos: qos & !EXTENDED,
        extra,
        seq,
        version: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn contents(store: &RetainedStore) -> Vec<(String, String, u8)> {
        store
            .iter()
            .map(|(s, r)| {
                (
                    String::from_utf8_lossy(s).into_owned(),
                    String::from_utf8_lossy(&r.payload).into_owned(),
                    r.qos,
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn keeps_the_latest_value_of_each_subject_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        {
            let mut store = RetainedStore::open(path, None, false).unwrap();
            store.set("a".into(), "1".into(), 1, None);
            store.set("b".into(), "2".into(), 0, None);
            let extra = Extra {
                headers: Some("NATS/1.0\r\nk: v\r\n\r\n".into()),
                reply: Some("r".into()),
                sub_id: 0,
            };
            store.set("c".into(), "3".into(), 1, Some(Box::new(extra)));
            store.set("a".into(), "4".into(), 0, None);
            store.set("b".into(), Bytes::new(), 0, None);
            store.log().unwrap().clone().commit().await;
            // Dropped without a shutdown, as in a crash
        }
        let store = RetainedStore::open(path, None, false).unwrap();
        assert_eq!(
            contents(&store),
            vec![("a".into(), "4".into(), 0), ("c".into(), "3".into(), 1)]
        );
        let extra = store.messages[&Bytes::from("c")].extra.as_deref().unwrap();
        assert_eq!(extra.reply.as_deref(), Some(&b"r"[..]));
        assert_eq!(
            extra.headers.as_deref(),
            Some(&b"NATS/1.0\r\nk: v\r\n\r\n"[..])
        );
    }

    #[tokio::test]
    async fn a_long_lived_message_does_not_keep_old_segments() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let mut store = RetainedStore::open(path, None, false).unwrap();
        store.set("config".into(), "kept".into(), 1, None);
        // About 40 MiB of updates to another subject
        let payload = Bytes::from(vec![b'x'; 4096]);
        for _ in 0..10_000 {
            store.set("status".into(), payload.clone(), 0, None);
        }
        store.log().unwrap().clone().commit().await;
        let size: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(size < 8 * 1024 * 1024, "log is {size} bytes");
        drop(store);
        let store = RetainedStore::open(path, None, false).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(&store.messages[&Bytes::from("config")].payload[..], b"kept");
    }

    #[tokio::test]
    async fn a_message_that_was_not_saved_is_saved_when_it_is_sent_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let mut store = RetainedStore::open(path, None, false).unwrap();
        store.set("health".into(), "up".into(), 1, None);
        // As after an append that failed
        store.messages.get_mut(&Bytes::from("health")).unwrap().seq = 0;
        let writes = store.log().unwrap().writes();
        store.set("health".into(), "up".into(), 1, None);
        assert!(store.log().unwrap().writes() > writes);
        assert_ne!(store.messages[&Bytes::from("health")].seq, 0);
    }

    #[tokio::test]
    async fn setting_the_same_message_again_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let mut store = RetainedStore::open(path, None, false).unwrap();
        store.set("health".into(), "up".into(), 1, None);
        let writes = store.log().unwrap().writes();
        store.set("health".into(), "up".into(), 1, None);
        assert_eq!(store.log().unwrap().writes(), writes);
        store.set("health".into(), "up".into(), 0, None);
        assert!(store.log().unwrap().writes() > writes);
    }

    #[tokio::test]
    async fn a_power_cut_brings_back_the_last_synced_value_rather_than_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (disk, recent) = (path.join("disk"), path.join("recent"));
        let mut store = RetainedStore::open(&disk, Some(&recent), false).unwrap();
        store.set("twin".into(), "1".into(), 1, None);
        let log = store.log().unwrap().clone();
        log.clone().sync(std::time::Duration::ZERO).await;
        store.set("twin".into(), "2".into(), 1, None);
        log.commit().await;
        drop(store);
        // After a crash, the new value; then the power is cut
        let store = RetainedStore::open(&disk, Some(&recent), false).unwrap();
        assert_eq!(contents(&store), vec![("twin".into(), "2".into(), 1)]);
        store.log().unwrap().clone().commit().await;
        drop(store);
        std::fs::remove_dir_all(&recent).unwrap();
        let store = RetainedStore::open(&disk, Some(&recent), false).unwrap();
        assert_eq!(contents(&store), vec![("twin".into(), "1".into(), 1)]);
    }
}
