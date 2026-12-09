//! On-disk queue of the QoS 1 and 2 messages owed to persistent sessions
//!
//! A message routed to a persistent session is appended here before the
//! publisher gets its PUBACK, and deleted once the subscriber acknowledges
//! it. After a crash, the records left are the messages still owed. It uses
//! the same segment store as JetStream streams, with the session's client id
//! as the subject.

use crate::store::StoreConfig;
use crate::store::StoreError;
use crate::store::StreamStore;
use crate::store::SyncPolicy;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use camino::Utf8Path;
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::watch;
use tracing::error;

pub(crate) struct Journal {
    store: Mutex<StreamStore>,
    /// `fsync` before acknowledging publishes, as JetStream's `sync_interval: always`
    sync_always: bool,
    /// Sequence of the last record appended
    appended: AtomicU64,
    /// With `sync_always`: every record up to this sequence is on disk
    synced: watch::Sender<u64>,
}

/// A message owed to a session, as stored
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owed {
    pub seq: u64,
    pub topic: Bytes,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
}

impl Journal {
    /// Opens the journal and returns the messages still owed, by client id
    pub fn open(
        dir: &Utf8Path,
        sync_always: bool,
    ) -> Result<(Journal, HashMap<String, Vec<Owed>>), StoreError> {
        let config = StoreConfig {
            // Syncs are run by the owner: before acks, or on a timer.
            sync: SyncPolicy::Never,
            ..StoreConfig::default()
        };
        let mut store = StreamStore::open(dir, config)?;
        let mut owed: HashMap<String, Vec<Owed>> = HashMap::new();
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
            let client_id = String::from_utf8_lossy(&msg.subject).into_owned();
            match decode(msg.seq, msg.payload) {
                Some(m) => owed.entry(client_id).or_default().push(m),
                None => {
                    store.delete(msg.seq)?;
                }
            }
        }
        let last = store.state().last_seq;
        Ok((
            Journal {
                store: Mutex::new(store),
                sync_always,
                appended: AtomicU64::new(last),
                synced: watch::Sender::new(last),
            },
            owed,
        ))
    }

    /// Records a message owed to `client_id`; returns its sequence
    pub fn append(
        &self,
        client_id: &[u8],
        topic: &[u8],
        payload: &[u8],
        qos: u8,
        retain: bool,
    ) -> Result<u64, StoreError> {
        let mut record = Vec::with_capacity(4 + topic.len() + payload.len());
        record.put_u8(qos);
        record.put_u8(u8::from(retain));
        record.put_u16(topic.len() as u16);
        record.put_slice(topic);
        record.put_slice(payload);
        let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64;
        let seq = self
            .store
            .lock()
            .unwrap()
            .append(client_id, None, &record, now)?;
        self.appended.store(seq, Ordering::Release);
        Ok(seq)
    }

    pub fn sync_always(&self) -> bool {
        self.sync_always
    }

    /// Sequence of the last record appended, to tell whether routing a
    /// message added any
    pub fn appended(&self) -> u64 {
        self.appended.load(Ordering::Acquire)
    }

    /// The message was delivered (or is no longer owed)
    pub fn remove(&self, seq: u64) -> Result<(), StoreError> {
        self.store.lock().unwrap().delete(seq).map(|_| ())
    }

    /// Makes every record appended so far durable: written to the operating
    /// system, and with `sync_always` synced to disk. Called before publishers
    /// are acknowledged. Concurrent commits share one sync: a commit that
    /// finds another one's sync running waits for it instead of starting one.
    pub async fn commit(self: Arc<Self>) {
        if !self.sync_always {
            if let Err(e) = self.store.lock().unwrap().flush() {
                error!("Failed to write the MQTT session queue: {e}");
            }
            return;
        }
        self.sync().await;
    }

    /// Syncs every record appended so far to disk, off the async runtime;
    /// also run on a timer
    pub async fn sync(self: Arc<Self>) {
        let mut synced = self.synced.subscribe();
        loop {
            let (target, work) = {
                let mut store = self.store.lock().unwrap();
                let target = store.state().last_seq;
                if *synced.borrow_and_update() >= target {
                    return;
                }
                (target, store.take_sync_work())
            };
            match work {
                Ok(Some(work)) => {
                    match tokio::task::spawn_blocking(move || work.run()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => error!("Failed to sync the MQTT session queue: {e}"),
                        Err(e) => error!("Failed to sync the MQTT session queue: {e}"),
                    }
                    self.synced.send_if_modified(|s| {
                        let advance = *s < target;
                        *s = (*s).max(target);
                        advance
                    });
                    return;
                }
                // Another commit took the work; its sync covers these records.
                Ok(None) => {
                    if synced.changed().await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    error!("Failed to write the MQTT session queue: {e}");
                    return;
                }
            }
        }
    }
}

fn decode(seq: u64, mut record: Bytes) -> Option<Owed> {
    if record.remaining() < 4 {
        return None;
    }
    let qos = record.get_u8();
    let retain = record.get_u8() == 1;
    let topic_len = usize::from(record.get_u16());
    if record.remaining() < topic_len {
        return None;
    }
    let topic = record.split_to(topic_len);
    Some(Owed {
        seq,
        topic,
        payload: record,
        qos,
        retain,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[tokio::test]
    async fn keeps_owed_messages_until_they_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        {
            let (journal, owed) = Journal::open(path, false).unwrap();
            assert!(owed.is_empty());
            let a = journal.append(b"dev1", b"cmd/a", b"1", 1, false).unwrap();
            journal.append(b"dev1", b"cmd/b", b"2", 2, true).unwrap();
            journal.append(b"dev2", b"cmd/c", b"3", 1, false).unwrap();
            journal.remove(a).unwrap();
            Arc::new(journal).commit().await;
            // Dropped without a sync, as in a crash: written data must be read back.
        }
        let (_, owed) = Journal::open(path, false).unwrap();
        assert_eq!(
            owed["dev1"],
            vec![Owed {
                seq: 2,
                topic: Bytes::from_static(b"cmd/b"),
                payload: Bytes::from_static(b"2"),
                qos: 2,
                retain: true,
            }]
        );
        assert_eq!(owed["dev2"].len(), 1);
    }

    #[tokio::test]
    async fn concurrent_commits_all_wait_for_a_sync_covering_their_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, true).unwrap();
        let journal = Arc::new(journal);
        for round in 1..=3u64 {
            journal.append(b"dev1", b"cmd/a", b"1", 1, false).unwrap();
            let commits: Vec<_> = (0..4)
                .map(|_| tokio::spawn(journal.clone().commit()))
                .collect();
            for commit in commits {
                commit.await.unwrap();
            }
            assert_eq!(*journal.synced.borrow(), round);
        }
    }
}
