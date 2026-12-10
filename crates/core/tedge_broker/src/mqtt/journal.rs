//! Logs on disk for MQTT state that must survive a crash
//!
//! A [Journal] is a stream store (the same segment format as JetStream
//! streams) whose writes are committed before publishers are acknowledged.
//! Two are used:
//! - the queue of QoS 1 and 2 messages owed to persistent sessions, with the
//!   client id as the subject: a message is appended when it is routed to the
//!   session and deleted once the subscriber acknowledges it;
//! - retained messages ([super::retained]), with the NATS subject as the
//!   subject.
//!
//! The store removes a segment only once every record before it is deleted,
//! so one long-lived record (a message owed to a device that stays offline,
//! a retained message that never changes) would keep every later segment.
//! The journal therefore moves its oldest record to the end once the log
//! spans far more records than are live. A moved record keeps the sequence
//! it was known by: [Journal::remove] finds it at its new place. Its record
//! header holds its original order, so records come back in that order
//! after a restart.

use crate::store::StoreConfig;
use crate::store::StoreError;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use crate::store::SyncPolicy;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use camino::Utf8Path;
use portable_atomic::AtomicU64;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::sync::watch;
use tracing::error;

/// Records the log may span beyond twice the live ones before the oldest is
/// moved to the end
const COMPACT_SLACK: u64 = 1024;

pub(crate) struct Journal {
    /// What it holds, for log messages
    name: &'static str,
    inner: Mutex<Inner>,
    /// `fsync` before acknowledging publishes, as JetStream's `sync_interval: always`
    sync_always: bool,
    /// Appends and deletes so far; changed under the lock
    writes: AtomicU64,
    /// Every write up to this count is on disk
    synced: watch::Sender<u64>,
}

struct Inner {
    store: StreamStore,
    /// Sequence a moved record is known by → where it is now
    moved_to: HashMap<u64, u64>,
    /// The reverse of `moved_to`
    known_as: HashMap<u64, u64>,
}

/// A message owed to a session, as stored
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Owed {
    pub seq: u64,
    pub topic: Bytes,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
    pub extra: Extra,
}

/// What a message owed to a session carries for MQTT 5 clients
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Extra {
    /// Properties as NATS headers ([super::meta])
    pub headers: Option<Bytes>,
    /// The response topic, as a NATS subject
    pub reply: Option<Bytes>,
    /// Subscription identifier, 0 for none
    pub sub_id: u32,
}

impl Extra {
    fn is_empty(&self) -> bool {
        self.headers.is_none() && self.reply.is_none() && self.sub_id == 0
    }
}

/// Record flags: the message is retained, the record has an [Extra]
const RETAINED: u8 = 1;
const EXTENDED: u8 = 2;

impl Journal {
    /// Opens a journal and returns the records in it, in the order they
    /// were first written
    pub fn open_records(
        name: &'static str,
        dir: &Utf8Path,
        sync_always: bool,
    ) -> Result<(Journal, Vec<StoredMessage>), StoreError> {
        let config = StoreConfig {
            // Syncs are run by the owner: before acks, or on a timer.
            sync: SyncPolicy::Never,
            ..StoreConfig::default()
        };
        let mut store = StreamStore::open(dir, config)?;
        let mut records = Vec::new();
        let mut seq = 0;
        while let Some(msg) = store.next_from(seq + 1)? {
            seq = msg.seq;
            records.push(msg);
        }
        records.sort_by_key(order);
        Ok((
            Journal {
                name,
                inner: Mutex::new(Inner {
                    store,
                    moved_to: HashMap::new(),
                    known_as: HashMap::new(),
                }),
                sync_always,
                writes: AtomicU64::new(0),
                synced: watch::Sender::new(0),
            },
            records,
        ))
    }

    /// Opens the session queue and returns the messages still owed, by client id
    pub fn open(
        dir: &Utf8Path,
        sync_always: bool,
    ) -> Result<(Journal, HashMap<String, Vec<Owed>>), StoreError> {
        let (journal, records) = Journal::open_records("MQTT session queue", dir, sync_always)?;
        let mut owed: HashMap<String, Vec<Owed>> = HashMap::new();
        for msg in records {
            let client_id = String::from_utf8_lossy(&msg.subject).into_owned();
            match decode(msg.seq, msg.payload) {
                Some(m) => owed.entry(client_id).or_default().push(m),
                None => journal.remove(msg.seq)?,
            }
        }
        Ok((journal, owed))
    }

    /// Appends a record; returns the sequence it is known by
    pub fn append_record(&self, subject: &[u8], record: &[u8]) -> Result<u64, StoreError> {
        let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64;
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.store.append(subject, None, record, now)?;
        self.writes.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = self.compact(&mut inner) {
            error!("Failed to compact the {}: {e}", self.name);
        }
        Ok(seq)
    }

    /// Records a message owed to `client_id`; returns its sequence
    #[cfg(test)]
    pub fn append(
        &self,
        client_id: &[u8],
        topic: &[u8],
        payload: &[u8],
        qos: u8,
        retain: bool,
    ) -> Result<u64, StoreError> {
        self.append_with(client_id, topic, payload, qos, retain, &Extra::default())
    }

    /// Records a message owed to `client_id`, with its MQTT 5 extras;
    /// returns its sequence
    pub fn append_with(
        &self,
        client_id: &[u8],
        topic: &[u8],
        payload: &[u8],
        qos: u8,
        retain: bool,
        extra: &Extra,
    ) -> Result<u64, StoreError> {
        let mut record = Vec::with_capacity(4 + topic.len() + payload.len());
        record.put_u8(qos);
        let flags = if retain { RETAINED } else { 0 };
        record.put_u8(if extra.is_empty() {
            flags
        } else {
            flags | EXTENDED
        });
        record.put_u16(topic.len() as u16);
        record.put_slice(topic);
        if !extra.is_empty() {
            record.put_u32(extra.sub_id);
            put_optional(&mut record, extra.headers.as_deref());
            put_optional(&mut record, extra.reply.as_deref());
        }
        record.put_slice(payload);
        self.append_record(client_id, &record)
    }

    /// Appends and deletes so far, to tell whether routing a message wrote any
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Acquire)
    }

    /// Deletes the record known by this sequence
    pub fn remove(&self, seq: u64) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let at = match inner.moved_to.remove(&seq) {
            Some(at) => {
                inner.known_as.remove(&at);
                at
            }
            None => seq,
        };
        if inner.store.delete(at)? {
            self.writes.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Moves the oldest record to the end if the log spans far more records
    /// than are live
    fn compact(&self, inner: &mut Inner) -> Result<(), StoreError> {
        let state = inner.store.state();
        if state.msgs == 0 || state.last_seq - state.first_seq < 2 * state.msgs + COMPACT_SLACK {
            return Ok(());
        }
        let Some(oldest) = inner.store.next_from(state.first_seq)? else {
            return Ok(());
        };
        let order = order(&oldest).to_be_bytes();
        // Timestamps stay in write order: the store assumes they do not go back.
        let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64;
        let at = inner
            .store
            .append(&oldest.subject, Some(&order), &oldest.payload, now)?;
        inner.store.delete(oldest.seq)?;
        self.writes.fetch_add(2, Ordering::AcqRel);
        let known_as = inner.known_as.remove(&oldest.seq).unwrap_or(oldest.seq);
        inner.moved_to.insert(known_as, at);
        inner.known_as.insert(at, known_as);
        Ok(())
    }

    /// Makes every write so far durable: written to the operating system,
    /// and with `sync_always` synced to disk. Called before publishers
    /// are acknowledged. Concurrent commits share one sync: a commit that
    /// finds another one's sync running waits for it instead of starting one.
    pub async fn commit(self: Arc<Self>) {
        if !self.sync_always {
            if let Err(e) = self.inner.lock().unwrap().store.flush() {
                error!("Failed to write the {}: {e}", self.name);
            }
            return;
        }
        self.sync().await;
    }

    /// Syncs every write so far to disk, off the async runtime; also run on
    /// a timer
    pub async fn sync(self: Arc<Self>) {
        let mut synced = self.synced.subscribe();
        loop {
            let (target, work) = {
                let mut inner = self.inner.lock().unwrap();
                let target = self.writes.load(Ordering::Acquire);
                if *synced.borrow_and_update() >= target {
                    return;
                }
                (target, inner.store.take_sync_work())
            };
            match work {
                Ok(Some(work)) => {
                    match tokio::task::spawn_blocking(move || work.run()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => error!("Failed to sync the {}: {e}", self.name),
                        Err(e) => error!("Failed to sync the {}: {e}", self.name),
                    }
                    self.synced.send_if_modified(|s| {
                        let advance = *s < target;
                        *s = (*s).max(target);
                        advance
                    });
                    return;
                }
                // Another commit took the work; its sync covers these writes.
                Ok(None) => {
                    if synced.changed().await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    error!("Failed to write the {}: {e}", self.name);
                    return;
                }
            }
        }
    }
}

/// Where a record belongs in the order records were first written
fn order(record: &StoredMessage) -> u64 {
    record
        .headers
        .as_ref()
        .and_then(|h| <[u8; 8]>::try_from(&h[..]).ok())
        .map_or(record.seq, u64::from_be_bytes)
}

/// Writes a length (u32, `u32::MAX` for none) and the bytes
pub(crate) fn put_optional(out: &mut Vec<u8>, bytes: Option<&[u8]>) {
    match bytes {
        Some(bytes) => {
            out.put_u32(bytes.len() as u32);
            out.put_slice(bytes);
        }
        None => out.put_u32(u32::MAX),
    }
}

/// Reads what [put_optional] wrote; `None` if the record is cut short
pub(crate) fn get_optional(record: &mut Bytes) -> Option<Option<Bytes>> {
    if record.remaining() < 4 {
        return None;
    }
    match record.get_u32() {
        u32::MAX => Some(None),
        len if record.remaining() >= len as usize => Some(Some(record.split_to(len as usize))),
        _ => None,
    }
}

fn decode(seq: u64, mut record: Bytes) -> Option<Owed> {
    if record.remaining() < 4 {
        return None;
    }
    let qos = record.get_u8();
    let flags = record.get_u8();
    let topic_len = usize::from(record.get_u16());
    if record.remaining() < topic_len {
        return None;
    }
    let topic = record.split_to(topic_len);
    let mut extra = Extra::default();
    if flags & EXTENDED != 0 {
        if record.remaining() < 4 {
            return None;
        }
        extra.sub_id = record.get_u32();
        extra.headers = get_optional(&mut record)?;
        extra.reply = get_optional(&mut record)?;
    }
    Some(Owed {
        seq,
        topic,
        payload: record,
        qos,
        retain: flags & RETAINED != 0,
        extra,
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
                extra: Extra::default(),
            }]
        );
        assert_eq!(owed["dev2"].len(), 1);
    }

    #[tokio::test]
    async fn keeps_the_mqtt_5_extras_of_a_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let extra = Extra {
            headers: Some(Bytes::from_static(b"NATS/1.0\r\na: 1\r\n\r\n")),
            reply: None,
            sub_id: 7,
        };
        {
            let (journal, _) = Journal::open(path, false).unwrap();
            journal
                .append_with(b"dev1", b"cmd/a", b"1", 1, true, &extra)
                .unwrap();
            journal
                .append_with(
                    b"dev1",
                    b"cmd/b",
                    b"",
                    2,
                    false,
                    &Extra {
                        reply: Some("r".into()),
                        ..Extra::default()
                    },
                )
                .unwrap();
            Arc::new(journal).commit().await;
        }
        let (_, owed) = Journal::open(path, false).unwrap();
        let owed = &owed["dev1"];
        assert_eq!(
            (owed[0].extra.clone(), owed[0].retain, &owed[0].payload[..]),
            (extra, true, &b"1"[..])
        );
        assert_eq!(owed[1].extra.reply.as_deref(), Some(&b"r"[..]));
        assert_eq!(owed[1].extra.headers, None);
        assert!(owed[1].payload.is_empty());
    }

    #[tokio::test]
    async fn an_old_record_does_not_keep_later_segments_and_keeps_its_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, false).unwrap();
        // Owed to a device that stays offline
        let first = journal
            .append(b"dev1", b"cmd/a", b"first", 1, false)
            .unwrap();
        let second = journal
            .append(b"dev1", b"cmd/a", b"second", 1, false)
            .unwrap();
        // About 40 MiB delivered to an online one meanwhile
        let payload = vec![b'x'; 4096];
        for _ in 0..10_000 {
            let seq = journal
                .append(b"dev2", b"cmd/b", &payload, 1, false)
                .unwrap();
            journal.remove(seq).unwrap();
        }
        Arc::new(journal).commit().await;
        let size: u64 = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum();
        assert!(size < 8 * 1024 * 1024, "journal is {size} bytes");

        let (journal, owed) = Journal::open(path, false).unwrap();
        let payloads: Vec<_> = owed["dev1"].iter().map(|m| m.payload.clone()).collect();
        assert_eq!(payloads, vec![Bytes::from("first"), Bytes::from("second")]);
        assert!(!owed.contains_key("dev2"));
        // Removing by the sequences known before the moves and the restart
        journal.remove(owed["dev1"][0].seq).unwrap();
        journal.remove(owed["dev1"][1].seq).unwrap();
        drop(journal);
        let (_, owed) = Journal::open(path, false).unwrap();
        assert!(owed.is_empty());
        let _ = (first, second);
    }

    #[tokio::test]
    async fn a_moved_record_is_removed_by_its_original_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, false).unwrap();
        let kept = journal.append(b"dev1", b"cmd/a", b"1", 1, false).unwrap();
        for _ in 0..5_000 {
            let seq = journal.append(b"dev2", b"cmd/b", b"x", 1, false).unwrap();
            journal.remove(seq).unwrap();
        }
        journal.remove(kept).unwrap();
        drop(journal);
        let (_, owed) = Journal::open(path, false).unwrap();
        assert!(owed.is_empty());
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
            assert_eq!(*journal.synced.borrow(), journal.writes());
            assert_eq!(journal.writes(), round);
        }
    }
}
