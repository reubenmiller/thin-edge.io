//! Retained MQTT messages: in memory, and with persistence in a [Journal]
//!
//! Setting a retained message appends a record (NATS subject → QoS and
//! payload) and deletes the record it replaces; clearing one deletes its
//! record. The publisher's PUBACK waits until these writes are committed.
//!
//! The journal keeps the log compact (see [super::journal]).

use super::journal::Journal;
use crate::store::StoreError;
use bytes::Bytes;
use camino::Utf8Path;
use std::collections::BTreeMap;
use std::sync::Arc;
use tracing::error;

#[derive(Clone)]
pub(crate) struct Retained {
    pub payload: Bytes,
    pub qos: u8,
    /// Sequence its record is known by in the log, or 0
    seq: u64,
}

#[derive(Default)]
pub(crate) struct RetainedStore {
    log: Option<Arc<Journal>>,
    /// NATS subject → message
    messages: BTreeMap<Bytes, Retained>,
}

impl RetainedStore {
    /// Opens the log in `dir` and loads the retained messages from it
    pub fn open(dir: &Utf8Path, sync_always: bool) -> Result<RetainedStore, StoreError> {
        let (log, records) = Journal::open_records("retained MQTT messages", dir, sync_always)?;
        let mut store = RetainedStore {
            log: Some(Arc::new(log)),
            ..RetainedStore::default()
        };
        for record in records {
            let Some((&qos, payload)) = record.payload.split_first() else {
                store.remove_record(record.seq);
                continue;
            };
            let retained = Retained {
                payload: record.payload.slice(record.payload.len() - payload.len()..),
                qos,
                seq: record.seq,
            };
            // A crash between writing a record and deleting the one it
            // replaces leaves both: the newer one wins.
            if let Some(old) = store.messages.insert(record.subject, retained) {
                store.remove_record(old.seq);
            }
        }
        Ok(store)
    }

    /// The log, if the messages are persisted
    pub fn log(&self) -> Option<&Arc<Journal>> {
        self.log.as_ref()
    }

    /// Sets the retained message for a subject; an empty payload clears it
    pub fn set(&mut self, subject: Bytes, payload: Bytes, qos: u8) {
        let old = self.messages.remove(&subject);
        if !payload.is_empty() {
            let seq = self.append(&subject, qos, &payload);
            self.messages
                .insert(subject, Retained { payload, qos, seq });
        }
        // Deleted after the new record is written, so a crash in between
        // keeps one of the two.
        if let Some(old) = old {
            self.remove_record(old.seq);
        }
    }

    pub fn iter(&self) -> impl Iterator<Item = (&Bytes, &Retained)> {
        self.messages.iter()
    }

    pub fn len(&self) -> usize {
        self.messages.len()
    }

    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }

    fn append(&self, subject: &[u8], qos: u8, payload: &[u8]) -> u64 {
        let Some(log) = &self.log else {
            return 0;
        };
        let mut record = Vec::with_capacity(1 + payload.len());
        record.push(qos);
        record.extend_from_slice(payload);
        match log.append_record(subject, &record) {
            Ok(seq) => seq,
            Err(e) => {
                error!("Failed to save a retained MQTT message: {e}");
                0
            }
        }
    }

    fn remove_record(&self, seq: u64) {
        if let Some(log) = &self.log {
            if let Err(e) = log.remove(seq) {
                error!("Failed to delete a retained MQTT message: {e}");
            }
        }
    }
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
            let mut store = RetainedStore::open(path, false).unwrap();
            store.set("a".into(), "1".into(), 1);
            store.set("b".into(), "2".into(), 0);
            store.set("c".into(), "3".into(), 1);
            store.set("a".into(), "4".into(), 0);
            store.set("b".into(), Bytes::new(), 0);
            store.log().unwrap().clone().commit().await;
            // Dropped without a shutdown, as in a crash
        }
        let store = RetainedStore::open(path, false).unwrap();
        assert_eq!(
            contents(&store),
            vec![("a".into(), "4".into(), 0), ("c".into(), "3".into(), 1)]
        );
    }

    #[tokio::test]
    async fn a_long_lived_message_does_not_keep_old_segments() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let mut store = RetainedStore::open(path, false).unwrap();
        store.set("config".into(), "kept".into(), 1);
        // About 40 MiB of updates to another subject
        let payload = Bytes::from(vec![b'x'; 4096]);
        for _ in 0..10_000 {
            store.set("status".into(), payload.clone(), 0);
        }
        store.log().unwrap().clone().commit().await;
        let size: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(size < 8 * 1024 * 1024, "log is {size} bytes");
        drop(store);
        let store = RetainedStore::open(path, false).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(&store.messages[&Bytes::from("config")].payload[..], b"kept");
    }
}
