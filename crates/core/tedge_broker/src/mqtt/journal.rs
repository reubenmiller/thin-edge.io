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
//! # Sparing the flash
//!
//! Nearly every record is short-lived: a queued message is acknowledged within
//! milliseconds, a retained status is replaced by the next one. Writing them to
//! the disk only to delete them would wear out the flash of a device for
//! nothing. So records first go to a second store, in a directory in RAM
//! (tmpfs, such as /run/tedge-broker), and only those still live after a while
//! are moved to the store on disk ([Journal::sync]). A crash of the broker loses
//! nothing, as both stores are read back; a power cut loses at most what was
//! acknowledged since the last sync, which is what the sync interval promises
//! anyway. Without a RAM-backed directory, or when every acknowledgement has to
//! be on disk (`sync_interval: always`), records go to the disk directly.
//!
//! A record on disk whose replacement (a newer retained message) is still in RAM
//! is kept until the replacement is on disk, so that a power cut brings back the
//! older value rather than none.
//!
//! # Compaction
//!
//! The store removes a segment only once every record before it is deleted,
//! so one long-lived record (a message owed to a device that stays offline,
//! a retained message that never changes) would keep every later segment.
//! The journal therefore moves its oldest record to the end once the log
//! spans far more than is live. A record is known by an id, stored in its
//! header, that stays the same wherever it is moved to; ids grow, so records
//! come back in the order they were first written after a restart.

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
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tracing::debug;
use tracing::error;
use tracing::warn;

/// Records a store may span beyond twice the live ones before the oldest is
/// moved to the end
const COMPACT_SLACK: u64 = 1024;
/// Segments of deleted records a store may keep, likewise
const COMPACT_SEGMENTS: u64 = 4;

/// Segment size of the store in RAM: small, as its files take memory
const RECENT_SEGMENT: u64 = 128 * 1024;
/// Live records kept in RAM at most; beyond it, they all go to the disk
const RECENT_BYTES: u64 = 4 * 1024 * 1024;

pub(crate) struct Journal {
    /// What it holds, for log messages
    name: &'static str,
    inner: Mutex<Inner>,
    /// `fsync` before acknowledging publishes, as JetStream's `sync_interval: always`
    sync_always: bool,
    /// Appends and deletes so far; changed under the lock
    writes: AtomicU64,
    /// Those of them that changed the store on disk
    disk_writes: AtomicU64,
    /// Every write to the store on disk up to this count is synced
    synced: watch::Sender<u64>,
}

struct Inner {
    disk: StreamStore,
    /// New records, in a RAM-backed directory
    recent: Option<StreamStore>,
    /// Record id → where it is now
    records: HashMap<u64, Place>,
    next_id: u64,
}

#[derive(Clone, Copy)]
enum Place {
    /// Sequence in the store on disk
    Disk(u64),
    Recent {
        /// Sequence in the store in RAM
        seq: u64,
        /// When it, or the first of the records it replaced since, was written
        since: Instant,
        /// The record on disk to delete once this one is on disk
        replaces: Option<u64>,
    },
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
    /// Opens a journal and returns the records in it, by id, in the order
    /// they were first written. `recent` is a RAM-backed directory for new
    /// records, not used with `sync_always`.
    pub fn open_records(
        name: &'static str,
        dir: &Utf8Path,
        recent: Option<&Utf8Path>,
        sync_always: bool,
    ) -> Result<(Journal, Vec<StoredMessage>), StoreError> {
        // Syncs are run by the owner: before acks, or on a timer.
        let disk_config = StoreConfig {
            sync: SyncPolicy::Never,
            ..StoreConfig::default()
        };
        let recent_config = StoreConfig {
            segment_size: RECENT_SEGMENT,
            // All of it, as its messages are deleted soon
            cached_segments: (2 * RECENT_BYTES / RECENT_SEGMENT) as usize,
            in_ram: true,
            ..disk_config.clone()
        };
        let mut disk = StreamStore::open(dir, disk_config)?;
        let mut records = Vec::new();
        let mut places = HashMap::new();
        let mut next_id = disk.state().last_seq + 1;
        let mut seq = 0;
        while let Some(mut msg) = disk.next_from(seq + 1)? {
            seq = msg.seq;
            msg.seq = id_of(&msg);
            next_id = next_id.max(msg.seq + 1);
            places.insert(msg.seq, Place::Disk(seq));
            records.push(msg);
        }
        let recent = recent.filter(|_| !sync_always).and_then(|dir| {
            // What cannot be read back there is lost, but not the rest
            StreamStore::open(dir, recent_config.clone())
                .or_else(|e| {
                    warn!("Discarding the {name} in {dir}: {e}");
                    let _ = std::fs::remove_dir_all(dir);
                    StreamStore::open(dir, recent_config.clone())
                })
                .inspect_err(|e| warn!("The {name} go to disk directly: {e}"))
                .ok()
        });
        let mut inner = Inner {
            disk,
            recent,
            records: places,
            next_id,
        };
        if let Some(recent) = inner.recent.as_mut() {
            let mut seq = 0;
            while let Some(mut msg) = recent.next_from(seq + 1)? {
                seq = msg.seq;
                msg.seq = id_of(&msg);
                if inner.records.contains_key(&msg.seq) {
                    // The broker stopped while moving it to the disk
                    recent.delete(seq)?;
                    continue;
                }
                inner.next_id = inner.next_id.max(msg.seq + 1);
                let place = Place::Recent {
                    seq,
                    since: Instant::now(),
                    replaces: None,
                };
                inner.records.insert(msg.seq, place);
                records.push(msg);
            }
        }
        records.sort_by_key(|r| r.seq);
        Ok((
            Journal {
                name,
                inner: Mutex::new(inner),
                sync_always,
                writes: AtomicU64::new(0),
                disk_writes: AtomicU64::new(0),
                synced: watch::Sender::new(0),
            },
            records,
        ))
    }

    /// Opens the session queue and returns the messages still owed, by client id
    pub fn open(
        dir: &Utf8Path,
        recent: Option<&Utf8Path>,
        sync_always: bool,
    ) -> Result<(Journal, HashMap<String, Vec<Owed>>), StoreError> {
        let (journal, records) =
            Journal::open_records("queued MQTT messages", dir, recent, sync_always)?;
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

    /// Appends a record; returns its id
    pub fn append_record(&self, subject: &[u8], record: &[u8]) -> Result<u64, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let id = inner.next_id;
        inner.next_id += 1;
        let place = match inner.append_recent(id, subject, record) {
            Some(place) => place,
            None => {
                let place = Place::Disk(inner.append_disk(id, subject, record)?);
                self.disk_writes.fetch_add(1, Ordering::AcqRel);
                place
            }
        };
        inner.records.insert(id, place);
        self.writes.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = self.tidy(&mut inner) {
            error!("Failed to compact the {}: {e}", self.name);
        }
        Ok(id)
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

    /// Deletes a record
    pub fn remove(&self, id: u64) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let Some(place) = inner.records.remove(&id) else {
            return Ok(());
        };
        self.writes.fetch_add(1, Ordering::AcqRel);
        match place {
            Place::Disk(seq) => self.delete_on_disk(&mut inner, seq),
            Place::Recent { seq, replaces, .. } => {
                inner.delete_recent(seq);
                match replaces.and_then(|old| inner.records.remove(&old)) {
                    Some(Place::Disk(seq)) => self.delete_on_disk(&mut inner, seq),
                    _ => Ok(()),
                }
            }
        }
    }

    /// Deletes the record `old` in favor of `new`, which was appended after it.
    /// If only `old` is on disk, that waits until `new` is too.
    pub fn supersede(&self, old: u64, new: u64) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let inner = &mut *inner;
        let Some(from) = inner.records.get(&old).copied() else {
            return Ok(());
        };
        let Some(to) = inner.records.get_mut(&new) else {
            return Ok(());
        };
        if let Place::Recent {
            since, replaces, ..
        } = to
        {
            match from {
                Place::Disk(_) => {
                    *replaces = Some(old);
                    return Ok(());
                }
                Place::Recent {
                    seq,
                    since: first,
                    replaces: older,
                } => {
                    // As old as the first change that is not on disk, so that
                    // a value that keeps changing gets there too
                    *since = first;
                    *replaces = older;
                    inner.records.remove(&old);
                    inner.delete_recent(seq);
                    self.writes.fetch_add(1, Ordering::AcqRel);
                    return Ok(());
                }
            }
        }
        inner.records.remove(&old);
        self.writes.fetch_add(1, Ordering::AcqRel);
        match from {
            Place::Disk(seq) => self.delete_on_disk(inner, seq),
            Place::Recent { seq, .. } => {
                inner.delete_recent(seq);
                Ok(())
            }
        }
    }

    fn delete_on_disk(&self, inner: &mut Inner, seq: u64) -> Result<(), StoreError> {
        if inner.disk.delete(seq)? {
            self.disk_writes.fetch_add(1, Ordering::AcqRel);
        }
        Ok(())
    }

    /// Keeps the stores small, after an append
    fn tidy(&self, inner: &mut Inner) -> Result<(), StoreError> {
        let moved = compact(&mut inner.disk, StoreConfig::default().segment_size)?;
        for (id, seq) in moved {
            inner.records.insert(id, Place::Disk(seq));
            self.disk_writes.fetch_add(2, Ordering::AcqRel);
        }
        let Some(recent) = inner.recent.as_mut() else {
            return Ok(());
        };
        if recent.state().bytes > RECENT_BYTES {
            return self.settle(inner, Duration::ZERO);
        }
        for (id, moved_to) in compact(recent, RECENT_SEGMENT)? {
            if let Some(Place::Recent { seq, .. }) = inner.records.get_mut(&id) {
                *seq = moved_to;
            }
        }
        Ok(())
    }

    /// Moves the records that have been in RAM for `age` to the disk
    fn settle(&self, inner: &mut Inner, age: Duration) -> Result<(), StoreError> {
        let Some(recent) = inner.recent.as_mut() else {
            return Ok(());
        };
        if recent.state().msgs == 0 {
            return Ok(());
        }
        let mut due: Vec<(u64, u64, Option<u64>)> = inner
            .records
            .iter()
            .filter_map(|(id, place)| match place {
                Place::Recent {
                    seq,
                    since,
                    replaces,
                } if since.elapsed() >= age => Some((*id, *seq, *replaces)),
                _ => None,
            })
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        due.sort_unstable();
        for (id, seq, replaces) in &due {
            let Some(record) = recent.get(*seq)? else {
                inner.records.remove(id);
                continue;
            };
            let at = append(&mut inner.disk, *id, &record.subject, &record.payload)?;
            inner.records.insert(*id, Place::Disk(at));
            self.disk_writes.fetch_add(1, Ordering::AcqRel);
            if let Some(Place::Disk(old)) = replaces.and_then(|old| inner.records.remove(&old)) {
                if inner.disk.delete(old)? {
                    self.disk_writes.fetch_add(1, Ordering::AcqRel);
                }
            }
        }
        // Out of the broker's memory before they leave the other store
        inner.disk.flush()?;
        for (_, seq, _) in due {
            recent.delete(seq)?;
        }
        Ok(())
    }

    /// Writes buffered records out, so that they survive the broker
    fn flush(&self) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if let Some(Err(e)) = inner.recent.as_mut().map(|recent| recent.flush()) {
            // Such as a full tmpfs. Its records are still in memory.
            warn!("The {} go to disk directly from now on: {e}", self.name);
            self.settle(&mut inner, Duration::ZERO)?;
            inner.recent = None;
        }
        inner.disk.flush()
    }

    /// Makes every write so far survive the broker: written to the operating
    /// system, and with `sync_always` synced to disk. Called before publishers
    /// are acknowledged. Concurrent commits share one sync: a commit that
    /// finds another one's sync running waits for it instead of starting one.
    pub async fn commit(self: Arc<Self>) {
        if !self.sync_always {
            if let Err(e) = self.flush() {
                error!("Failed to write the {}: {e}", self.name);
            }
            return;
        }
        self.sync(Duration::ZERO).await;
    }

    /// Makes the writes that are at least `age` old survive a power cut:
    /// moves them to the disk and syncs it, off the async runtime. Run on a
    /// timer, and with an age of zero to stop.
    pub async fn sync(self: Arc<Self>, age: Duration) {
        let mut synced = self.synced.subscribe();
        loop {
            let (target, work) = {
                let mut inner = self.inner.lock().unwrap();
                if let Err(e) = self.settle(&mut inner, age) {
                    error!("Failed to write the {} to disk: {e}", self.name);
                }
                let target = self.disk_writes.load(Ordering::Acquire);
                if *synced.borrow_and_update() >= target {
                    return;
                }
                (target, inner.disk.take_sync_work())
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

impl Inner {
    /// Appends to the store in RAM; `None` if there is none (any more)
    fn append_recent(&mut self, id: u64, subject: &[u8], record: &[u8]) -> Option<Place> {
        let recent = self.recent.as_mut()?;
        match append(recent, id, subject, record) {
            Ok(seq) => Some(Place::Recent {
                seq,
                since: Instant::now(),
                replaces: None,
            }),
            Err(e) => {
                debug!("Writing a record to disk directly: {e}");
                None
            }
        }
    }

    fn append_disk(&mut self, id: u64, subject: &[u8], record: &[u8]) -> Result<u64, StoreError> {
        append(&mut self.disk, id, subject, record)
    }

    /// Deletes a record in RAM. If that fails, the record comes back after a
    /// crash of the broker, and is delivered a second time
    fn delete_recent(&mut self, seq: u64) {
        if let Some(Err(e)) = self.recent.as_mut().map(|recent| recent.delete(seq)) {
            debug!("Failed to delete a record: {e}");
        }
    }
}

fn append(
    store: &mut StreamStore,
    id: u64,
    subject: &[u8],
    record: &[u8],
) -> Result<u64, StoreError> {
    // Timestamps stay in write order: the store assumes they do not go back.
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64;
    store.append(subject, Some(&id.to_be_bytes()), record, now)
}

/// Moves the oldest records to the end while the store spans far more than is
/// live; returns the ids of those moved, and their new sequences
fn compact(store: &mut StreamStore, segment: u64) -> Result<Vec<(u64, u64)>, StoreError> {
    let mut moved = Vec::new();
    // A few at a time: this runs with each append
    while moved.len() < 4 {
        let state = store.state();
        let sparse = state.last_seq.saturating_sub(state.first_seq)
            >= 2 * state.msgs + COMPACT_SLACK
            || store.file_bytes() > 2 * state.bytes + COMPACT_SEGMENTS * segment;
        if state.msgs == 0 || !sparse {
            break;
        }
        let Some(oldest) = store.next_from(state.first_seq)? else {
            break;
        };
        let id = id_of(&oldest);
        let at = append(store, id, &oldest.subject, &oldest.payload)?;
        store.delete(oldest.seq)?;
        moved.push((id, at));
    }
    Ok(moved)
}

/// The id of a record: in its header, or the sequence it was written with, in
/// logs of earlier versions
fn id_of(record: &StoredMessage) -> u64 {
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
            let (journal, owed) = Journal::open(path, None, false).unwrap();
            assert!(owed.is_empty());
            let a = journal.append(b"dev1", b"cmd/a", b"1", 1, false).unwrap();
            journal.append(b"dev1", b"cmd/b", b"2", 2, true).unwrap();
            journal.append(b"dev2", b"cmd/c", b"3", 1, false).unwrap();
            journal.remove(a).unwrap();
            Arc::new(journal).commit().await;
            // Dropped without a sync, as in a crash: written data must be read back.
        }
        let (_, owed) = Journal::open(path, None, false).unwrap();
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
            let (journal, _) = Journal::open(path, None, false).unwrap();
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
        let (_, owed) = Journal::open(path, None, false).unwrap();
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
        let (journal, _) = Journal::open(path, None, false).unwrap();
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

        let (journal, owed) = Journal::open(path, None, false).unwrap();
        let payloads: Vec<_> = owed["dev1"].iter().map(|m| m.payload.clone()).collect();
        assert_eq!(payloads, vec![Bytes::from("first"), Bytes::from("second")]);
        assert!(!owed.contains_key("dev2"));
        // Removing by the sequences known before the moves and the restart
        journal.remove(owed["dev1"][0].seq).unwrap();
        journal.remove(owed["dev1"][1].seq).unwrap();
        drop(journal);
        let (_, owed) = Journal::open(path, None, false).unwrap();
        assert!(owed.is_empty());
        let _ = (first, second);
    }

    #[tokio::test]
    async fn a_moved_record_is_removed_by_its_original_sequence() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, None, false).unwrap();
        let kept = journal.append(b"dev1", b"cmd/a", b"1", 1, false).unwrap();
        for _ in 0..5_000 {
            let seq = journal.append(b"dev2", b"cmd/b", b"x", 1, false).unwrap();
            journal.remove(seq).unwrap();
        }
        journal.remove(kept).unwrap();
        drop(journal);
        let (_, owed) = Journal::open(path, None, false).unwrap();
        assert!(owed.is_empty());
    }

    #[tokio::test]
    async fn concurrent_commits_all_wait_for_a_sync_covering_their_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, None, true).unwrap();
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

    /// A journal with a directory for recent records, both in `dir`
    fn open_two(dir: &Utf8Path) -> (Arc<Journal>, HashMap<String, Vec<Owed>>) {
        let (journal, owed) =
            Journal::open(&dir.join("disk"), Some(&dir.join("recent")), false).unwrap();
        (Arc::new(journal), owed)
    }

    /// What a power cut leaves: the RAM-backed directory is gone
    fn after_power_cut(dir: &Utf8Path) -> HashMap<String, Vec<Owed>> {
        std::fs::remove_dir_all(dir.join("recent")).unwrap();
        open_two(dir).1
    }

    fn size(dir: &Utf8Path) -> u64 {
        dir.read_dir_utf8()
            .unwrap()
            .map(|e| e.unwrap().metadata().unwrap().len())
            .sum()
    }

    #[tokio::test]
    async fn messages_delivered_before_the_sync_never_reach_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        for _ in 0..10_000 {
            let id = journal.append(b"c", b"t", b"payload", 1, false).unwrap();
            journal.clone().commit().await;
            journal.remove(id).unwrap();
        }
        journal.clone().sync(Duration::ZERO).await;
        assert_eq!(size(&dir.join("disk")), 0);
        assert_eq!(journal.disk_writes.load(Ordering::Relaxed), 0);
        assert!(size(&dir.join("recent")) < 1024 * 1024);
    }

    #[tokio::test]
    async fn a_crash_of_the_broker_loses_no_recent_message() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        journal.append(b"c", b"t", b"on disk", 1, false).unwrap();
        journal.clone().sync(Duration::ZERO).await;
        journal.append(b"c", b"t", b"recent", 1, false).unwrap();
        journal.clone().commit().await;
        let (journal, owed) = {
            drop(journal);
            open_two(dir)
        };
        let payloads: Vec<_> = owed["c"].iter().map(|m| m.payload.clone()).collect();
        assert_eq!(
            payloads,
            vec![Bytes::from("on disk"), Bytes::from("recent")]
        );
        for m in &owed["c"] {
            journal.remove(m.seq).unwrap();
        }
        drop(journal);
        assert!(open_two(dir).1.is_empty());
    }

    #[tokio::test]
    async fn a_power_cut_loses_only_what_was_not_due_for_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        let delivered = journal.append(b"c", b"t", b"1", 1, false).unwrap();
        journal.append(b"c", b"t", b"2", 1, false).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        journal.remove(delivered).unwrap();
        journal.append(b"c", b"t", b"3", 1, false).unwrap();
        journal.clone().sync(Duration::from_millis(40)).await;
        drop(journal);
        let owed = after_power_cut(dir);
        assert_eq!(owed["c"].len(), 1);
        assert_eq!(&owed["c"][0].payload[..], b"2");
    }

    #[tokio::test]
    async fn a_record_moved_twice_or_left_in_both_stores_is_owed_once() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        journal.append(b"c", b"t", b"1", 1, false).unwrap();
        journal.clone().commit().await;
        // Killed between writing to the disk and deleting in RAM
        let copy = dir.join("copy");
        std::fs::create_dir(&copy).unwrap();
        for file in dir.join("recent").read_dir_utf8().unwrap() {
            let file = file.unwrap();
            std::fs::copy(file.path(), copy.join(file.file_name())).unwrap();
        }
        journal.clone().sync(Duration::ZERO).await;
        drop(journal);
        std::fs::remove_dir_all(dir.join("recent")).unwrap();
        std::fs::rename(&copy, dir.join("recent")).unwrap();
        assert_eq!(open_two(dir).1["c"].len(), 1);
        assert_eq!(after_power_cut(dir)["c"].len(), 1);
    }

    #[tokio::test]
    async fn a_replaced_record_stays_on_disk_until_its_replacement_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        let mut last = journal.append(b"c", b"t", b"0", 1, false).unwrap();
        journal.clone().sync(Duration::ZERO).await;
        let on_disk = size(&dir.join("disk"));
        for i in 1..=100 {
            let next = journal
                .append(b"c", b"t", i.to_string().as_bytes(), 1, false)
                .unwrap();
            journal.supersede(last, next).unwrap();
            last = next;
        }
        journal.clone().commit().await;
        assert_eq!(size(&dir.join("disk")), on_disk, "nothing written so far");
        assert_eq!(journal.inner.lock().unwrap().records.len(), 2);
        journal.clone().sync(Duration::ZERO).await;
        drop(journal);
        let owed = after_power_cut(dir);
        assert_eq!(owed["c"].len(), 1);
        assert_eq!(&owed["c"][0].payload[..], b"100");
    }

    #[tokio::test]
    async fn a_record_that_keeps_changing_still_reaches_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        let mut last = journal.append(b"c", b"t", b"0", 1, false).unwrap();
        for _ in 0..5 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let next = journal.append(b"c", b"t", b"new", 1, false).unwrap();
            journal.supersede(last, next).unwrap();
            last = next;
        }
        journal.clone().sync(Duration::from_millis(80)).await;
        drop(journal);
        assert_eq!(&after_power_cut(dir)["c"][0].payload[..], b"new");
    }

    #[tokio::test]
    async fn the_store_in_ram_stays_small_whatever_is_owed() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = open_two(dir);
        let payload = vec![b'x'; 16 * 1024];
        // One message that stays, among 32 MiB that do not
        journal
            .append(b"offline", b"t", b"first", 1, false)
            .unwrap();
        for _ in 0..2_000 {
            let id = journal.append(b"c", b"t", &payload, 1, false).unwrap();
            journal.remove(id).unwrap();
        }
        journal.clone().commit().await;
        assert!(size(&dir.join("recent")) < 1024 * 1024);
        assert_eq!(journal.disk_writes.load(Ordering::Relaxed), 0);
        // 16 MiB owed to a device that is offline
        for _ in 0..1_000 {
            journal
                .append(b"offline", b"t", &payload, 1, false)
                .unwrap();
        }
        journal.clone().commit().await;
        assert!(size(&dir.join("recent")) < 2 * RECENT_BYTES);
        drop(journal);
        let owed = open_two(dir).1;
        assert_eq!(owed["offline"].len(), 1_001);
        assert_eq!(&owed["offline"][0].payload[..], b"first");
    }
}
