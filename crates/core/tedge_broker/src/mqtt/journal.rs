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
//! nothing. So records first go to a second log ([RamLog]), in a directory in RAM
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

use crate::files::is_unreadable;
use crate::store::encode_ram_record;
use crate::store::At;
use crate::store::Cache;
use crate::store::RamLog;
use crate::store::StoreConfig;
use crate::store::StoreError;
use crate::store::Stored;
use crate::store::StoredMessage;
use crate::store::StreamStore;
use crate::store::SyncPolicy;
use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use camino::Utf8Path;
use portable_atomic::AtomicU64;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::hash::Hasher;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::sync::watch;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::warn;

/// Records a store may span beyond twice the live ones before the oldest is
/// moved to the end
const COMPACT_SLACK: u64 = 1024;
/// Segments of deleted records a store may keep, likewise
const COMPACT_SEGMENTS: u64 = 4;

/// Live records kept in RAM at most, unless the device has little of it
/// ([crate::limits]); beyond it, they all go to the disk
const RECENT_BYTES: u64 = 4 * 1024 * 1024;
/// How long to leave a disk alone that refused them, such as a full one
const SETTLE_RETRY: Duration = Duration::from_secs(1);

pub(crate) struct Journal {
    /// What it holds, for log messages
    name: &'static str,
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    /// `fsync` before acknowledging publishes, as JetStream's `sync_interval: always`
    sync_always: bool,
    /// Appends and deletes so far; changed under the lock
    writes: AtomicU64,
    refused: AtomicU64,
    /// Bytes of live records kept in RAM at most
    recent_bytes: AtomicU64,
    /// Changes when a sync ends, for those that wait for one of another commit
    sync_ended: watch::Sender<()>,
    /// Whether the last write or sync failed, to log it once
    failing: AtomicBool,
}

struct Inner {
    disk: StreamStore,
    /// New records, in a RAM-backed directory
    recent: Option<RamLog>,
    /// Record id → where it is now
    records: Places,
    /// Copies on disk of what a record there replaced, or was before it was
    /// moved: they are deleted once that is synced, or with it. The id of that
    /// record → the sync to wait for and the place, of each
    outdated: HashMap<u64, Vec<(u64, Stored)>, BuildHasherDefault<IdHasher>>,
    /// The records on disk before this sequence were moved, or are gone
    compacted: u64,
    /// Records went to the disk without being in RAM, since it was last flushed
    disk_only: bool,
    /// The records in RAM could not be moved to the disk: not before then again
    settle_after: Option<Instant>,
}

type Places = HashMap<u64, Place, BuildHasherDefault<IdHasher>>;

/// Hashes ids, which are given out one after the other: no client can choose
/// them to make them collide
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.write_u64(self.0 ^ u64::from(*byte));
        }
    }

    fn write_u64(&mut self, id: u64) {
        // Fibonacci hashing: spreads them over the high bits, too
        self.0 = id.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

#[derive(Clone, Copy)]
enum Place {
    /// In the store on disk
    Disk(Stored),
    Recent {
        /// Where in the log in RAM
        at: At,
        /// When it, or the first of the records it replaced since, was written
        since: Instant,
        /// The record on disk to delete once this one is on disk
        replaces: Option<u64>,
    },
}

impl Place {
    /// Whether it is the message `seq` on disk
    fn is_at(&self, seq: u64) -> bool {
        matches!(self, Place::Disk(stored) if stored.seq == seq)
    }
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
        let mut disk = StreamStore::open(dir, disk_config)?;
        let mut found: HashMap<u64, (Stored, StoredMessage)> = HashMap::new();
        let mut next_id = disk.state().last_seq.saturating_add(1);
        let mut seq = 0;
        if disk.state().msgs > 0 {
            if let Err(e) = disk.sync_files() {
                warn!("The {name} may not survive a power cut: {e}");
            }
        }
        while let Some(mut msg) = disk.next_from(seq + 1)? {
            seq = msg.seq;
            msg.seq = id_of(&msg);
            if msg.seq > MAX_ID {
                warn!("Dropping a damaged record of the {name}");
                disk.delete(seq)?;
                continue;
            }
            next_id = next_id.max(msg.seq + 1);
            // Both copies are left if the power failed while the record was
            // moved to the end; one that is deleted must not leave the other.
            let stored = disk.stored(seq)?;
            if let Some((old, _)) = found.insert(msg.seq, (stored, msg)) {
                disk.delete_stored(old)?;
            }
        }
        let mut places = Places::with_capacity_and_hasher(found.len(), Default::default());
        let mut records = Vec::with_capacity(found.len());
        for (id, (stored, msg)) in found {
            places.insert(id, Place::Disk(stored));
            records.push(msg);
        }
        let recent = recent.filter(|_| !sync_always).and_then(|dir| {
            // What cannot be read back there is lost, but not the rest
            RamLog::open(dir)
                .or_else(|e| match e {
                    // The next start may be able to read them
                    StoreError::Io { ref source, .. } if !is_unreadable(source) => Err(e),
                    e => {
                        warn!("Discarding the {name} in {dir}: {e}");
                        let _ = std::fs::remove_dir_all(dir);
                        RamLog::open(dir)
                    }
                })
                .inspect_err(|e| {
                    warn!("The {name} go to disk directly: {e}");
                    // Far from the ids of those in there, which are not known
                    next_id = next_id.saturating_add(UNREAD_IDS);
                })
                .ok()
        });
        let recent = recent.map(|opened| {
            let mut recent = opened.log;
            next_id = next_id.max(opened.next_id);
            let since = Instant::now();
            for (at, entry) in opened.records {
                if entry.id > MAX_ID || places.contains_key(&entry.id) {
                    // The broker stopped while moving it to the disk
                    recent.delete(entry.id, at);
                    continue;
                }
                let place = Place::Recent {
                    at,
                    since,
                    replaces: None,
                };
                places.insert(entry.id, place);
                records.push(StoredMessage {
                    seq: entry.id,
                    timestamp: 0,
                    subject: entry.subject,
                    headers: None,
                    payload: entry.payload,
                });
            }
            recent
        });
        let inner = Inner {
            disk,
            recent,
            records: places,
            outdated: HashMap::default(),
            compacted: 0,
            disk_only: false,
            settle_after: None,
        };
        records.sort_by_key(|r| r.seq);
        Ok((
            Journal {
                name,
                inner: Mutex::new(inner),
                next_id: AtomicU64::new(next_id.min(MAX_ID)),
                sync_always,
                writes: AtomicU64::new(0),
                refused: AtomicU64::new(0),
                recent_bytes: AtomicU64::new(RECENT_BYTES),
                sync_ended: watch::Sender::new(()),
                failing: AtomicBool::new(false),
            },
            records,
        ))
    }

    /// Sets how many bytes of live records are kept in RAM at most
    pub fn keep_recent(&self, bytes: u64) {
        self.recent_bytes.store(bytes, Ordering::Relaxed);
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
        // Encoded before the lock is taken: every publisher needs it. Records of
        // different publishers may be written in another order than their ids.
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let encoded = (!self.sync_always).then(|| encode_ram_record(id, subject, record));
        let since = Instant::now();
        let mut inner = self.inner.lock().unwrap();
        let recent = encoded.and_then(|encoded| inner.append_recent(id, &encoded, since));
        let place = match recent {
            Some(place) => place,
            None => {
                let appended = append(&mut inner.disk, id, subject, record);
                inner.disk_only = true;
                Place::Disk(appended.inspect_err(|e| {
                    self.refused.fetch_add(1, Ordering::AcqRel);
                    self.failed("write", e)
                })?)
            }
        };
        inner.records.insert(id, place);
        self.writes.fetch_add(1, Ordering::AcqRel);
        if let Err(e) = self.tidy(&mut inner) {
            self.failed("compact", &e);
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

    /// Appends that failed so far: these records are not even in memory here
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Acquire)
    }

    /// Appends and deletes so far, to tell whether routing a message wrote any
    pub fn writes(&self) -> u64 {
        self.writes.load(Ordering::Acquire)
    }

    /// Deletes a record
    pub fn remove(&self, id: u64) -> Result<(), StoreError> {
        self.remove_record(id)
            .inspect_err(|e| self.failed("write", e))
    }

    fn remove_record(&self, id: u64) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        self.remove_from(&mut inner, id)
    }

    /// Deletes several records, such as those of the messages that a client
    /// acknowledged together
    pub fn remove_all(&self, ids: impl Iterator<Item = u64>) {
        let mut inner = self.inner.lock().unwrap();
        for id in ids {
            if let Err(e) = self.remove_from(&mut inner, id) {
                self.failed("write", &e);
            }
        }
    }

    fn remove_from(&self, inner: &mut Inner, id: u64) -> Result<(), StoreError> {
        if !inner.records.contains_key(&id) {
            return Ok(());
        }
        self.writes.fetch_add(1, Ordering::AcqRel);
        inner.remove(id)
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
                    at,
                    since: first,
                    replaces: older,
                } => {
                    // As old as the first change that is not on disk, so that
                    // a value that keeps changing gets there too
                    *since = first;
                    *replaces = older;
                    inner.records.remove(&old);
                    inner.delete_recent(old, at);
                    self.writes.fetch_add(1, Ordering::AcqRel);
                    return Ok(());
                }
            }
        }
        self.writes.fetch_add(1, Ordering::AcqRel);
        match from {
            Place::Disk(_) => inner.outdate(old, new),
            Place::Recent { at, replaces, .. } => {
                // The new one was not even written yet
                let flushed = inner.disk.flush();
                inner.records.remove(&old);
                inner.delete_recent(old, at);
                if let Some(older) = replaces {
                    inner.outdate(older, new);
                }
                return flushed;
            }
        }
        Ok(())
    }

    /// Keeps the stores small, after an append
    fn tidy(&self, inner: &mut Inner) -> Result<(), StoreError> {
        let on_disk = inner.compact_disk();
        let Some(recent) = inner.recent.as_mut() else {
            return on_disk;
        };
        let most = self.recent_bytes.load(Ordering::Relaxed);
        if recent.live() > most && inner.settle_after.is_none_or(|at| at <= Instant::now()) {
            return on_disk.and(self.settle(inner, Duration::ZERO));
        }
        let in_ram = recent.compact(|id, to| match inner.records.get_mut(&id) {
            Some(Place::Recent { at, .. }) => {
                *at = to.unwrap_or(*at);
                Some(*at)
            }
            _ => None,
        });
        on_disk.and(in_ram)
    }

    /// Moves the records that have been in RAM for `age` to the disk
    fn settle(&self, inner: &mut Inner, age: Duration) -> Result<(), StoreError> {
        let Some(recent) = inner.recent.as_mut() else {
            return Ok(());
        };
        if recent.live() == 0 {
            return Ok(());
        }
        let mut due: Vec<(u64, At, Option<u64>)> = inner
            .records
            .iter()
            .filter_map(|(id, place)| match place {
                Place::Recent {
                    at,
                    since,
                    replaces,
                } if since.elapsed() >= age => Some((*id, *at, *replaces)),
                _ => None,
            })
            .collect();
        if due.is_empty() {
            return Ok(());
        }
        due.sort_unstable_by_key(|(id, ..)| *id);
        let mut cache = Cache::default();
        let mut moved = Vec::with_capacity(due.len());
        let mut lost = Vec::new();
        let mut result = Ok(());
        for (id, at, replaces) in due {
            let appended = match recent.read(id, at, &mut cache) {
                Ok(record) => append(&mut inner.disk, id, &record.subject, &record.payload),
                Err(e @ StoreError::Corrupt { .. }) => {
                    error!("Lost one of the {}: {e}", self.name);
                    lost.push(id);
                    continue;
                }
                // Not in the way of the others
                Err(e) => {
                    result = Err(e);
                    continue;
                }
            };
            match appended {
                Ok(seq) => moved.push((id, at, replaces, seq)),
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        // Out of the broker's memory before they leave the other store
        if let Err(e) = inner.disk.flush() {
            // They stay where they are, and their copies are not needed
            for (id, .., seq) in moved {
                let _ = inner.delete_on_disk(id, seq);
            }
            inner.settle_after = Some(Instant::now() + SETTLE_RETRY);
            return Err(e);
        }
        inner.settle_after = result.is_err().then(|| Instant::now() + SETTLE_RETRY);
        for (id, at, replaces, seq) in moved {
            inner.records.insert(id, Place::Disk(seq));
            inner.delete_recent(id, at);
            if let Some(old) = replaces {
                inner.outdate(old, id);
            }
        }
        for id in lost {
            inner.lose_recent(id);
        }
        // Before any of them is deleted on disk, as it would come back
        if let Some(Err(e)) = inner.recent.as_mut().map(|recent| recent.flush()) {
            debug!("Failed to write the {} in RAM: {e}", self.name);
        }
        result
    }

    /// Writes buffered records out. Returns whether they survive the broker, as
    /// those in RAM do even if the disk fails, and that failure.
    fn flush(&self) -> (bool, Result<(), StoreError>) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(Err(e)) = inner.recent.as_mut().map(|recent| recent.flush()) {
            // Such as a full tmpfs. Its records are still in memory.
            if let Err(e) = self.settle(&mut inner, Duration::ZERO) {
                return (false, Err(e));
            }
            warn!("The {} go to disk directly from now on: {e}", self.name);
            if let Some(recent) = inner.recent.take() {
                // What is in its files is out of date from now on
                recent.discard();
            }
        }
        // Next to a log in RAM, the disk's buffer has only copies and deletes,
        // unless a record could not be written there
        let result = inner.disk.flush();
        inner.disk_only &= result.is_err();
        let in_ram = inner.recent.is_some() && !inner.disk_only;
        (result.is_ok() || in_ram, result)
    }

    /// Makes every write so far survive the broker: written to the operating
    /// system, and with `sync_always` synced to disk. Called before publishers
    /// are acknowledged. Concurrent commits share one sync: a commit that
    /// finds another one's sync running waits for it instead of starting one.
    ///
    /// Returns whether it succeeded. If not, the records are still in memory.
    pub async fn commit(self: Arc<Self>) -> bool {
        if self.sync_always {
            return self.sync(Duration::ZERO).await;
        }
        let (safe, result) = self.flush();
        self.report("write", result) || safe
    }

    /// Makes the writes that are at least `age` old survive a power cut:
    /// moves them to the disk and syncs it, off the async runtime. Run on a
    /// timer, and with an age of zero to stop. Returns whether it succeeded.
    pub async fn sync(self: Arc<Self>, age: Duration) -> bool {
        let synced = self.clone().sync_older(age).await;
        if !synced && age.is_zero() {
            // The files are left as they are, for the next start
            let inner = self.inner.lock().unwrap();
            let in_ram = |p: &&Place| matches!(p, Place::Recent { .. });
            let left = inner.records.values().filter(in_ram).count();
            if left > 0 {
                error!(
                    "{left} of the {} are in RAM only, as they cannot be written to the disk: \
                     start the broker again once it has space, before the device is restarted",
                    self.name
                );
            }
        }
        synced
    }

    async fn sync_older(self: Arc<Self>, age: Duration) -> bool {
        // Off the runtime, as it may write megabytes to a slow disk
        let journal = self.clone();
        let settled = tokio::task::spawn_blocking(move || {
            let mut inner = journal.inner.lock().unwrap();
            let settled = journal.settle(&mut inner, age);
            // Deletes in RAM go first: without them, what is deleted on disk
            // would come back from there
            let flushed = inner.recent.as_mut().map_or(Ok(()), |r| r.flush());
            inner.disk.flush()?;
            Ok((inner.disk.sync_mark(), settled.and(flushed)))
        })
        .await;
        // Even if some records could not be moved, those that were are synced
        let (mark, settled) = match settled {
            Ok(Ok(done)) => done,
            Ok(Err(e)) => return self.report("write", Err(e)),
            Err(e) => {
                error!("Failed to write the {}: {e}", self.name);
                return false;
            }
        };
        let mut ended = self.sync_ended.subscribe();
        loop {
            ended.borrow_and_update();
            let work = {
                let mut inner = self.inner.lock().unwrap();
                if inner.disk.is_synced(mark) {
                    inner.delete_outdated();
                    drop(inner);
                    return self.report("write", settled);
                }
                inner.disk.take_sync_work()
            };
            match work {
                Ok(Some(work)) => {
                    let result = tokio::task::spawn_blocking(move || work.run()).await;
                    self.sync_ended.send_replace(());
                    match result {
                        // An earlier one may still be running
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return self.report("sync", Err(e)),
                        Err(e) => {
                            error!("Failed to sync the {}: {e}", self.name);
                            return false;
                        }
                    }
                }
                // Another commit took the work; its sync covers these writes.
                Ok(None) => {
                    if ended.changed().await.is_err() {
                        return false;
                    }
                }
                Err(e) => return self.report("write", Err(e)),
            }
        }
    }

    #[cfg(test)]
    pub fn refuse_writes(&self, refuse: bool) {
        self.inner.lock().unwrap().disk.refuse_writes(refuse);
    }

    /// Logs a failure when it starts and when it ends, not every time
    fn report(&self, action: &str, result: Result<(), StoreError>) -> bool {
        match result {
            Ok(()) => {
                if self.failing.swap(false, Ordering::Relaxed) {
                    info!("The {} can be written again", self.name);
                }
                true
            }
            Err(e) => {
                self.failed(action, &e);
                false
            }
        }
    }

    fn failed(&self, action: &str, e: &StoreError) {
        if !self.failing.swap(true, Ordering::Relaxed) {
            error!(
                "Failed to {action} the {}, which are kept in memory until it works again: {e}",
                self.name
            );
        }
    }
}

impl Inner {
    /// Appends to the log in RAM; `None` if there is none (any more)
    fn append_recent(&mut self, id: u64, encoded: &[u8], since: Instant) -> Option<Place> {
        let recent = self.recent.as_mut()?;
        match recent.append(id, encoded) {
            Ok(at) => Some(Place::Recent {
                at,
                since,
                replaces: None,
            }),
            Err(e) => {
                debug!("Writing a record to disk directly: {e}");
                None
            }
        }
    }

    /// Deletes a record, and what is left of those it replaced
    fn remove(&mut self, id: u64) -> Result<(), StoreError> {
        let mut result = Ok(());
        let mut next = Some(id);
        while let Some(id) = next.take() {
            for (_, stored) in self.outdated.remove(&id).unwrap_or_default() {
                result = result.and(self.delete_on_disk(id, stored));
            }
            match self.records.remove(&id) {
                Some(Place::Disk(stored)) => result = result.and(self.delete_on_disk(id, stored)),
                Some(Place::Recent { at, replaces, .. }) => {
                    self.delete_recent(id, at);
                    next = replaces;
                }
                None => {}
            }
        }
        result
    }

    /// Forgets a record in RAM that cannot be read. The one on disk that it
    /// replaced stays in its place: an older value is better than none.
    fn lose_recent(&mut self, id: u64) {
        let Some(Place::Recent { at, replaces, .. }) = self.records.remove(&id) else {
            return;
        };
        self.delete_recent(id, at);
        if let Some(old) = replaces {
            if let Some(place) = self.records.remove(&old) {
                self.records.insert(id, place);
            }
            if let Some(copies) = self.outdated.remove(&old) {
                self.outdated.insert(id, copies);
            }
        }
    }

    fn delete_on_disk(&mut self, id: u64, stored: Stored) -> Result<(), StoreError> {
        let deleted = self.disk.delete_stored(stored);
        deleted.map(drop).inspect_err(|_| {
            // Again with the next sync, or it would be back after a restart
            self.outdated.entry(id).or_default().push((0, stored));
        })
    }

    /// Has the record `old`, which is on disk, deleted once `new` is synced there
    fn outdate(&mut self, old: u64, new: u64) {
        let mut copies = self.outdated.remove(&old).unwrap_or_default();
        if let Some(Place::Disk(stored)) = self.records.remove(&old) {
            copies.push((self.disk.sync_mark(), stored));
        }
        if !copies.is_empty() {
            self.outdated.entry(new).or_default().extend(copies);
        }
    }

    /// Deletes the outdated copies on disk that are no longer needed
    fn delete_outdated(&mut self) {
        let disk = &mut self.disk;
        self.outdated.retain(|_, copies| {
            copies.retain(|(mark, stored)| {
                let deleted = disk.is_synced(*mark).then(|| disk.delete_stored(*stored));
                if let Some(Err(e)) = &deleted {
                    debug!("Failed to delete a record: {e}");
                }
                // Those that failed are tried again with the next sync
                !matches!(deleted, Some(Ok(_)))
            });
            !copies.is_empty()
        });
    }

    /// Moves the oldest records on disk to the end while its files span far more
    /// than is live
    fn compact_disk(&mut self) -> Result<(), StoreError> {
        let segment = StoreConfig::default().segment_size;
        let mut moved = 0;
        // A few at a time: this runs with each append
        while moved < 4 {
            let state = self.disk.state();
            let sparse = |disk: &StreamStore, from: u64| {
                state.last_seq.saturating_sub(from) >= 2 * state.msgs + COMPACT_SLACK
                    || disk.file_bytes_from(from) > 2 * state.bytes + COMPACT_SEGMENTS * segment
            };
            let from = self.compacted.max(state.first_seq);
            if state.msgs == 0 || !sparse(&self.disk, from) {
                break;
            }
            let Some(oldest) = self.disk.next_from(from)? else {
                break;
            };
            // Those before it wait for a sync to be deleted, or are gone
            self.compacted = oldest.seq;
            if !sparse(&self.disk, oldest.seq) {
                break;
            }
            let id = id_of(&oldest);
            // Otherwise it is outdated, and waits to be deleted
            let place = self.records.get(&id).copied();
            if let Some(Place::Disk(old)) = place.filter(|p| p.is_at(oldest.seq)) {
                let new = append(&mut self.disk, id, &oldest.subject, &oldest.payload)?;
                self.records.insert(id, Place::Disk(new));
                let mark = self.disk.sync_mark();
                let outdated = self.outdated.entry(id).or_default();
                outdated.push((mark, old));
                moved += 1;
            }
            self.compacted = oldest.seq + 1;
        }
        Ok(())
    }

    /// Deletes a record in RAM. If that fails, the record comes back after a
    /// crash of the broker, and is delivered a second time
    fn delete_recent(&mut self, id: u64, at: At) {
        if let Some(recent) = self.recent.as_mut() {
            recent.delete(id, at);
        }
    }
}

fn append(
    store: &mut StreamStore,
    id: u64,
    subject: &[u8],
    record: &[u8],
) -> Result<Stored, StoreError> {
    // Timestamps stay in write order: the store assumes they do not go back.
    let now = time::OffsetDateTime::now_utc().unix_timestamp_nanos() as i64;
    store.store(subject, Some(&id.to_be_bytes()), record, now)
}

/// The largest id of a record; a larger one is damaged, and none is left after it
const MAX_ID: u64 = u64::MAX / 2;
/// More ids than were ever given to records in RAM that are not on disk
const UNREAD_IDS: u64 = 1 << 40;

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

    fn owed_seqs(path: &Utf8Path, recent: Option<&Utf8Path>) -> Vec<u64> {
        let (_, owed) = Journal::open(path, recent, false).unwrap();
        let mut seqs: Vec<u64> = owed.values().flatten().map(|o| o.seq).collect();
        seqs.sort_unstable();
        seqs
    }

    #[tokio::test]
    async fn a_full_disk_loses_nothing_that_was_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let (path, ram) = (root.join("disk"), root.join("ram"));
        let (journal, _) = Journal::open(&path, Some(&ram), false).unwrap();
        let journal = Arc::new(journal);
        let mut owed = vec![journal.append(b"dev", b"t", b"1", 1, false).unwrap()];
        assert!(journal.clone().sync(Duration::ZERO).await);

        journal.inner.lock().unwrap().disk.refuse_writes(true);
        for _ in 0..3 {
            owed.push(journal.append(b"dev", b"t", b"2", 1, false).unwrap());
            // Written to RAM, so it survives the broker, but not a power cut
            assert!(journal.clone().commit().await);
            assert!(!journal.clone().sync(Duration::ZERO).await);
        }
        // Nothing half-moved: each record is still there once
        assert_eq!(owed_seqs(&path, Some(&ram)), owed);

        journal.inner.lock().unwrap().disk.refuse_writes(false);
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert_eq!(owed_seqs(&path, None), owed);
        for seq in &owed {
            journal.remove(*seq).unwrap();
        }
        assert!(journal.clone().sync(Duration::ZERO).await);
        drop(journal);
        assert_eq!(owed_seqs(&path, Some(&ram)), Vec::<u64>::new());
    }

    #[tokio::test]
    async fn a_write_that_must_be_synced_is_reported_when_it_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, None, true).unwrap();
        let journal = Arc::new(journal);
        let first = journal.append(b"dev", b"t", b"1", 1, false).unwrap();
        assert!(journal.clone().commit().await);
        journal.inner.lock().unwrap().disk.refuse_writes(true);
        let second = journal.append(b"dev", b"t", b"2", 1, false).unwrap();
        assert!(!journal.clone().commit().await);
        journal.inner.lock().unwrap().disk.refuse_writes(false);
        assert!(journal.clone().commit().await);
        assert_eq!(owed_seqs(path, None), vec![first, second]);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn messages_in_ram_that_cannot_be_read_for_now_stay() {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let (path, ram) = (root.join("disk"), root.join("ram"));
        let (journal, _) = Journal::open(&path, Some(&ram), false).unwrap();
        let journal = Arc::new(journal);
        let owed = journal.append(b"dev", b"t", b"1", 1, false).unwrap();
        assert!(journal.clone().commit().await);
        drop(journal);

        // Its name leads to itself: a stand-in for too many open files
        let file = ram.join("00000000000000000001.log");
        let content = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&file, &file).unwrap();
        assert_eq!(owed_seqs(&path, Some(&ram)), Vec::<u64>::new());
        assert!(file.is_symlink());

        std::fs::remove_file(&file).unwrap();
        std::fs::write(&file, content).unwrap();
        assert_eq!(owed_seqs(&path, Some(&ram)), vec![owed]);
    }

    #[test]
    fn both_copies_of_a_moved_record_count_as_one() {
        // The power fails after a record was written again at the end, and
        // before the delete of the first copy reached the disk
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, None, false).unwrap();
        let id = journal.append(b"dev", b"t", b"1", 1, false).unwrap();
        {
            let mut inner = journal.inner.lock().unwrap();
            let record = inner.disk.next_from(1).unwrap().unwrap();
            append(&mut inner.disk, id, &record.subject, &record.payload).unwrap();
        }
        drop(journal);
        let (journal, owed) = Journal::open(path, None, false).unwrap();
        assert_eq!(owed["dev"].len(), 1);
        journal.remove(id).unwrap();
        drop(journal);
        assert_eq!(owed_seqs(path, None), Vec::<u64>::new());
    }

    #[test]
    fn a_damaged_id_leaves_ids_for_new_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap();
        let (journal, _) = Journal::open(path, None, false).unwrap();
        for id in [u64::MAX, u64::MAX - 1] {
            let mut inner = journal.inner.lock().unwrap();
            append(&mut inner.disk, id, b"dev", b"\x01\x00\x00\x01t").unwrap();
        }
        drop(journal);
        let (journal, owed) = Journal::open(path, None, false).unwrap();
        assert!(owed.is_empty());
        let a = journal.append(b"dev", b"t", b"1", 1, false).unwrap();
        let b = journal.append(b"dev", b"t", b"2", 1, false).unwrap();
        assert!(a < b);
        drop(journal);
        assert_eq!(owed_seqs(path, None), vec![a, b]);
    }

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
            assert!(!journal.inner.lock().unwrap().disk.is_dirty());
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
        assert_eq!(journal.inner.lock().unwrap().disk.state().last_seq, 0);
        assert!(size(&dir.join("recent")) < 1024 * 1024);
    }

    fn on_disk(journal: &Journal) -> Vec<Vec<u8>> {
        let mut inner = journal.inner.lock().unwrap();
        let (mut seq, mut found) = (0, Vec::new());
        while let Some(msg) = inner.disk.next_from(seq + 1).unwrap() {
            seq = msg.seq;
            found.push(msg.payload.to_vec());
        }
        found
    }

    #[tokio::test]
    async fn a_record_leaves_its_place_on_disk_once_its_copy_is_synced() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let open = || {
            let (journal, records) = Journal::open_records("records", dir, None, false).unwrap();
            let records: Vec<_> = records.iter().map(|r| r.payload.to_vec()).collect();
            (Arc::new(journal), records)
        };
        let (journal, _) = open();
        let kept = journal.append_record(b"s", b"kept").unwrap();
        for _ in 0..COMPACT_SLACK + 10 {
            let id = journal.append_record(b"s", b"other").unwrap();
            journal.remove(id).unwrap();
        }
        assert_eq!(on_disk(&journal), [b"kept", b"kept"]);
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert_eq!(on_disk(&journal), [b"kept"]);
        drop(journal);
        let (journal, records) = open();
        assert_eq!(records, [b"kept"]);
        // Removed before that, it is gone with all its copies
        for _ in 0..COMPACT_SLACK + 10 {
            let id = journal.append_record(b"s", b"other").unwrap();
            journal.remove(id).unwrap();
        }
        assert_eq!(on_disk(&journal).len(), 2);
        journal.remove(kept).unwrap();
        assert!(on_disk(&journal).is_empty());
        drop(journal);
        assert!(open().1.is_empty());
    }

    #[tokio::test]
    async fn a_replaced_record_stays_on_disk_until_the_new_one_is_synced() {
        let guard = tempfile::tempdir().unwrap();
        let (journal, _) = open_two(Utf8Path::from_path(guard.path()).unwrap());
        let mut last = journal.append_record(b"s", b"v0").unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        for value in [b"v1", b"v2"] {
            let new = journal.append_record(b"s", value).unwrap();
            journal.supersede(last, new).unwrap();
            last = new;
            let mut inner = journal.inner.lock().unwrap();
            journal.settle(&mut inner, Duration::ZERO).unwrap();
        }
        assert_eq!(on_disk(&journal), [b"v0", b"v1", b"v2"]);
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert_eq!(on_disk(&journal), [b"v2"]);
        journal.remove(last).unwrap();
        assert!(on_disk(&journal).is_empty());
    }

    /// Has the log in RAM refuse records, but not what it has collected
    fn fill_recent(journal: &Journal, dir: &Utf8Path) -> u64 {
        let big = journal.append_record(b"s", &vec![0; 200_000]).unwrap();
        std::fs::create_dir(dir.join("recent").join("00000000000000000002.log")).unwrap();
        big
    }

    #[tokio::test]
    async fn a_cleared_value_stays_away_though_a_later_one_was_not_in_ram() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        let v0 = journal.append_record(b"s", b"v0").unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        let v1 = journal.append_record(b"s", b"v1").unwrap();
        journal.supersede(v0, v1).unwrap();
        let big = fill_recent(&journal, dir);
        let v2 = journal.append_record(b"s", b"v2").unwrap();
        journal.supersede(v1, v2).unwrap();
        assert_eq!(on_disk(&journal), [b"v0", b"v2"]);
        journal.remove(v2).unwrap();
        journal.remove(big).unwrap();
        assert!(on_disk(&journal).is_empty());
    }

    #[tokio::test]
    async fn a_record_that_is_nowhere_is_not_committed() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        journal.append_record(b"s", b"first").unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        journal.refuse_writes(true);
        fill_recent(&journal, dir);
        assert!(journal.clone().commit().await);
        journal.append_record(b"s", b"not in RAM").unwrap();
        assert!(!journal.clone().commit().await);
        journal.refuse_writes(false);
        assert!(journal.clone().commit().await);
    }

    #[tokio::test]
    async fn a_file_lost_in_ram_does_not_keep_others_from_the_disk() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        journal.append_record(b"s", &vec![0; 200_000]).unwrap();
        journal.append_record(b"s", b"second").unwrap();
        assert!(journal.clone().commit().await);
        std::fs::remove_file(dir.join("recent").join("00000000000000000001.log")).unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert_eq!(on_disk(&journal), [b"second"]);
    }

    #[tokio::test]
    async fn a_value_lost_in_ram_leaves_the_older_one_on_disk() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        let v0 = journal.append_record(b"s", b"v0").unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        let v1 = journal.append_record(b"s", &vec![0; 200_000]).unwrap();
        journal.supersede(v0, v1).unwrap();
        assert!(journal.clone().commit().await);
        std::fs::remove_file(dir.join("recent").join("00000000000000000001.log")).unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert_eq!(on_disk(&journal), [b"v0"]);
        // It goes with the value that was lost
        journal.remove(v1).unwrap();
        assert!(on_disk(&journal).is_empty());
    }

    #[tokio::test]
    async fn copies_that_a_full_disk_refused_do_not_come_back() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        // The disk's segment is almost full, so that the copies fill it
        let big = vec![0; 1_000_000];
        let first = journal.append_record(b"s", &big).unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        let ids: Vec<u64> = (0..2)
            .map(|_| journal.append_record(b"s", &vec![1; 60_000]).unwrap())
            .collect();
        journal.refuse_writes(true);
        assert!(!journal.clone().sync(Duration::ZERO).await);
        journal.refuse_writes(false);
        for id in ids {
            journal.remove(id).unwrap();
        }
        journal.remove(first).unwrap();
        assert!(journal.clone().sync(Duration::ZERO).await);
        assert!(on_disk(&journal).is_empty());
    }

    #[tokio::test]
    async fn a_full_tmpfs_loses_nothing() {
        let guard = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(guard.path()).unwrap();
        let (journal, _) = open_two(dir);
        journal.append(b"c", b"t", b"written", 1, false).unwrap();
        assert!(journal.clone().commit().await);
        {
            let mut inner = journal.inner.lock().unwrap();
            inner.recent.as_mut().unwrap().fail_writes();
        }
        journal.append(b"c", b"t", b"collected", 1, false).unwrap();
        assert!(journal.clone().commit().await);
        assert!(!dir.join("recent").exists());
        journal.append(b"c", b"t", b"on disk", 1, false).unwrap();
        assert!(journal.clone().commit().await);
        drop(journal);
        let (_, owed) = Journal::open(&dir.join("disk"), None, false).unwrap();
        let got: Vec<_> = owed["c"].iter().map(|m| m.payload.clone()).collect();
        assert_eq!(got, ["written", "collected", "on disk"]);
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
        assert_eq!(journal.inner.lock().unwrap().disk.state().last_seq, 0);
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
