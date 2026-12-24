//! Persistent message store for one stream
//!
//! Messages are appended to segment files named after the sequence of their
//! first message (`00000000000000000001.seg`). The last segment is the only
//! one written to; when it reaches the configured size a new one is started.
//! Old messages are removed from the front, whole segments at a time on disk.
//!
//! What survives a restart:
//! - every appended message up to the last completed write (a write cut
//!   short by a crash is truncated on open);
//! - explicit deletes, written as delete records;
//! - purges, recorded in `head.json` before segments are removed.
//!
//! Removal by limits (`max_msgs`, `max_bytes`, `max_age`) is not written
//! down: the limits are applied again when the store is opened.
//!
//! The API is synchronous. The broker calls it from a blocking task, never
//! directly from async code.

mod consumer;
mod record;

pub use consumer::ConsumerState;
pub use consumer::ConsumerStateError;

use crate::files::read_at;
use crate::files::write_atomically;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use record::Decoded;
use record::Record;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;

const SEGMENT_SUFFIX: &str = ".seg";
const HEAD_FILE: &str = "head.json";
/// Appends are collected in memory up to this size, then written with one call
const WRITE_BUFFER: usize = 64 * 1024;
/// Reads fetch at least this much, so replaying consecutive messages takes
/// one read per block instead of one per message
const READ_BLOCK: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncPolicy {
    /// `fsync` after every write: an acknowledged message survives power loss
    Always,
    /// `fsync` on a write when this much time has passed since the last one;
    /// the owner also calls [`StreamStore::sync`] on a timer so a quiet
    /// stream does not keep unsynced data for long
    Interval(Duration),
    /// Leave it to the operating system
    Never,
}

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub max_msgs: Option<u64>,
    pub max_bytes: Option<u64>,
    pub max_age: Option<Duration>,
    pub segment_size: u64,
    /// Indexes of segments other than the one being written that are kept in
    /// memory; for others, reading or deleting a message reads its segment
    pub cached_segments: usize,
    pub sync: SyncPolicy,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig {
            max_msgs: None,
            max_bytes: None,
            max_age: None,
            segment_size: 1024 * 1024,
            cached_segments: 2,
            sync: SyncPolicy::Interval(Duration::from_secs(1)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub seq: u64,
    /// Nanoseconds since the Unix epoch
    pub timestamp: i64,
    /// Slices of a shared read block; no copy per message
    pub subject: Bytes,
    pub headers: Option<Bytes>,
    pub payload: Bytes,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamState {
    pub msgs: u64,
    /// Stored bytes of the live messages, including record overhead
    pub bytes: u64,
    /// Sequence of the oldest message; `last_seq + 1` when the stream is empty
    pub first_seq: u64,
    pub last_seq: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("Failed to {action} {path}: {source}")]
    Io {
        action: &'static str,
        path: Utf8PathBuf,
        source: std::io::Error,
    },

    #[error("Corrupt record in {path} at offset {offset}")]
    Corrupt { path: Utf8PathBuf, offset: u64 },

    #[error("Invalid {HEAD_FILE} in {dir}: {source}")]
    Head {
        dir: Utf8PathBuf,
        source: serde_json::Error,
    },

    #[error("No sequence numbers left in {dir}")]
    SequencesExhausted { dir: Utf8PathBuf },
}

trait IoContext<T> {
    fn ctx(self, action: &'static str, path: &Utf8Path) -> Result<T, StoreError>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn ctx(self, action: &'static str, path: &Utf8Path) -> Result<T, StoreError> {
        self.map_err(|source| StoreError::Io {
            action,
            path: path.to_owned(),
            source,
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Head {
    first_seq: u64,
}

struct Segment {
    first_seq: u64,
    /// Sequence the next message in this segment would get
    next_seq: u64,
    /// Timestamp of the last message, base for the next timestamp delta
    last_ts: i64,
    len: u64,
    path: Utf8PathBuf,
    index: Option<SegmentIndex>,
}

struct SegmentIndex {
    file: File,
    /// One entry per message, in sequence order starting at `first_seq`
    entries: Vec<IndexEntry>,
}

#[derive(Clone, Copy)]
struct IndexEntry {
    offset: u32,
    len: u32,
    ts: i64,
}

pub struct StreamStore {
    dir: Utf8PathBuf,
    config: StoreConfig,
    segments: Vec<Segment>,
    writer: Option<File>,
    first_seq: u64,
    last_seq: u64,
    deleted: BTreeSet<u64>,
    msgs: u64,
    bytes: u64,
    /// First sequences of the non-active segments whose index is loaded
    cached: VecDeque<u64>,
    /// Records appended to the active segment but not yet written to it
    wbuf: Vec<u8>,
    read_cache: Option<ReadCache>,
    /// Data was written to the active segment since its last sync
    dirty: bool,
    /// Closed segments written to since their last sync
    unsynced: Vec<(Utf8PathBuf, File)>,
    /// Segment files were created or removed since the directory's last sync
    dir_dirty: bool,
    last_sync: Instant,
    /// Number of the last `SyncWork` taken
    sync_taken: u64,
    /// Which `SyncWork`s are done, updated by whichever thread runs them
    synced: Arc<Mutex<SyncProgress>>,
}

/// `SyncWork`s are numbered as they are taken, and may complete out of order
#[derive(Default)]
struct SyncProgress {
    /// Every `SyncWork` up to this one is done
    done_through: u64,
    /// Done ones beyond `done_through`
    done_later: BTreeSet<u64>,
}

impl SyncProgress {
    fn done(&mut self, number: u64) {
        if number <= self.done_through {
            return;
        }
        self.done_later.insert(number);
        while self.done_later.remove(&(self.done_through + 1)) {
            self.done_through += 1;
        }
    }
}

struct ReadCache {
    /// Segment the block belongs to
    first_seq: u64,
    offset: u64,
    data: Bytes,
}

/// Pending `fsync`s taken from a store, to run on another thread so the
/// store's owner does not wait for the disk
pub struct SyncWork {
    files: Vec<(Utf8PathBuf, File)>,
    dir: Option<Utf8PathBuf>,
    number: u64,
    synced: Arc<Mutex<SyncProgress>>,
}

impl SyncWork {
    pub fn run(self) -> Result<(), StoreError> {
        let result = self.sync();
        // Counted as done even if it failed: the caller reports the error,
        // and what waits on it must not wait forever.
        self.synced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .done(self.number);
        result
    }

    fn sync(&self) -> Result<(), StoreError> {
        for (path, file) in &self.files {
            file.sync_data().ctx("sync", path)?;
        }
        if let Some(dir) = &self.dir {
            sync_dir(dir)?;
        }
        Ok(())
    }
}

impl Drop for StreamStore {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            warn!("Failed to write buffered messages on close: {e}");
        }
    }
}

impl StreamStore {
    /// Opens the store in `dir`, creating it if needed and recovering from a crash
    pub fn open(dir: &Utf8Path, config: StoreConfig) -> Result<Self, StoreError> {
        std::fs::create_dir_all(dir).ctx("create", dir)?;
        let purged_to = read_head(dir)?.map_or(0, |h| h.first_seq);

        let mut names: Vec<(u64, Utf8PathBuf)> = Vec::new();
        for entry in dir.read_dir_utf8().ctx("read", dir)? {
            let entry = entry.ctx("read", dir)?;
            let name = entry.file_name();
            if let Some(seq) = name
                .strip_suffix(SEGMENT_SUFFIX)
                .and_then(|s| s.parse().ok())
            {
                names.push((seq, entry.path().to_owned()));
            }
        }
        names.sort_by_key(|(seq, _)| *seq);

        let mut store = StreamStore {
            dir: dir.to_owned(),
            config,
            segments: Vec::new(),
            writer: None,
            first_seq: 1,
            last_seq: 0,
            deleted: BTreeSet::new(),
            msgs: 0,
            bytes: 0,
            cached: VecDeque::new(),
            wbuf: Vec::new(),
            read_cache: None,
            dirty: false,
            unsynced: Vec::new(),
            dir_dirty: false,
            last_sync: Instant::now(),
            sync_taken: 0,
            synced: Arc::new(Mutex::new(SyncProgress::default())),
        };

        let count = names.len();
        let mut tombstones = Vec::new();
        for (i, (first_seq, path)) in names.into_iter().enumerate() {
            // Only a damaged or tampered directory has such files; using
            // them would give two messages the same sequence.
            let overlaps = store
                .segments
                .last()
                .is_some_and(|s| first_seq < s.next_seq);
            if first_seq == 0 || overlaps {
                warn!("Ignoring {path}: its sequence numbers are taken by other segments");
                continue;
            }
            let is_last = i + 1 == count;
            let scan = scan_segment(&path, is_last)?;
            let Some(next_seq) = first_seq.checked_add(scan.entries.len() as u64) else {
                warn!("Ignoring {path}: its sequence numbers run out");
                continue;
            };
            tombstones.extend(scan.tombstones);
            store.msgs += scan.entries.len() as u64;
            store.bytes += scan.entries.iter().map(|e| u64::from(e.len)).sum::<u64>();
            store.last_seq = store.last_seq.max(next_seq - 1);
            let index = if is_last {
                Some(SegmentIndex {
                    file: File::open(&path).ctx("open", &path)?,
                    entries: scan.entries,
                })
            } else {
                None
            };
            store.segments.push(Segment {
                first_seq,
                next_seq,
                last_ts: scan.last_ts,
                len: scan.len,
                path,
                index,
            });
        }

        store.first_seq = store.segments.first().map_or(1, |s| s.first_seq);
        store.last_seq = store.last_seq.max(purged_to.saturating_sub(1));
        if store.segments.is_empty() {
            store.first_seq = store.last_seq + 1;
        }
        // Messages counted above but already purged or deleted are taken off again.
        while store.first_seq < purged_to && store.first_seq <= store.last_seq {
            match store.segment_of(store.first_seq) {
                Some(_) => store.remove_first()?,
                // Between segments there is nothing to take off.
                None => store.first_seq = store.next_segment_start(store.first_seq).min(purged_to),
            }
        }
        store.first_seq = store.first_seq.max(purged_to);
        for seq in tombstones {
            store.forget(seq)?;
        }
        store.skip_dead_front();
        store.drop_consumed_segments()?;
        store.apply_limits(now_nanos())?;
        Ok(store)
    }

    pub fn state(&self) -> StreamState {
        StreamState {
            msgs: self.msgs,
            bytes: self.bytes,
            first_seq: self.first_seq,
            last_seq: self.last_seq,
        }
    }

    /// Size of the segment files, including the removed messages still in them
    pub fn file_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.len).sum()
    }

    /// Changes limits and sync policy, removing messages the new limits exclude
    pub fn reconfigure(&mut self, config: StoreConfig) -> Result<(), StoreError> {
        self.config = config;
        self.apply_limits(now_nanos())
    }

    /// Whether anything was written since the last sync
    pub fn is_dirty(&self) -> bool {
        self.dirty || !self.wbuf.is_empty() || !self.unsynced.is_empty() || self.dir_dirty
    }

    /// Writes buffered appends to the segment file (not necessarily to disk)
    ///
    /// Call it before acknowledging appended messages: buffered appends are
    /// lost if the process dies.
    pub fn flush(&mut self) -> Result<(), StoreError> {
        if self.wbuf.is_empty() {
            return Ok(());
        }
        let segment = self
            .segments
            .last()
            .expect("buffered appends belong to the active segment");
        let writer = self
            .writer
            .as_mut()
            .expect("buffered appends have a writer");
        writer.write_all(&self.wbuf).ctx("write", &segment.path)?;
        self.wbuf.clear();
        if self.wbuf.capacity() > 4 * WRITE_BUFFER {
            self.wbuf = Vec::new();
        }
        Ok(())
    }

    /// Takes what needs to be synced, so another thread can do it
    pub fn take_sync_work(&mut self) -> Result<Option<SyncWork>, StoreError> {
        self.flush()?;
        let mut files = std::mem::take(&mut self.unsynced);
        if self.dirty {
            if let (Some(writer), Some(segment)) = (&self.writer, self.segments.last()) {
                files.push((
                    segment.path.clone(),
                    writer.try_clone().ctx("open", &segment.path)?,
                ));
            }
        }
        let dir = self.dir_dirty.then(|| self.dir.clone());
        self.dirty = false;
        self.dir_dirty = false;
        self.last_sync = Instant::now();
        if files.is_empty() && dir.is_none() {
            return Ok(None);
        }
        self.sync_taken += 1;
        Ok(Some(SyncWork {
            files,
            dir,
            number: self.sync_taken,
            synced: self.synced.clone(),
        }))
    }

    /// A mark for everything written so far: once [`Self::is_synced`] says
    /// so for it, all of that is on disk, whichever thread synced it
    pub fn sync_mark(&self) -> u64 {
        // As `take_sync_work` decides whether there is anything to sync
        let unsynced = !self.wbuf.is_empty()
            || (self.dirty && self.writer.is_some())
            || !self.unsynced.is_empty()
            || self.dir_dirty;
        self.sync_taken + u64::from(unsynced)
    }

    /// Whether what was written before `mark` was taken is on disk
    pub fn is_synced(&self, mark: u64) -> bool {
        self.synced
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .done_through
            >= mark
    }

    /// Appends a message and returns its sequence number
    pub fn append(
        &mut self,
        subject: &[u8],
        headers: Option<&[u8]>,
        payload: &[u8],
        timestamp: i64,
    ) -> Result<u64, StoreError> {
        // The last one is kept unused, so `next_seq` always fits; only a
        // damaged head.json can bring the stream anywhere near it.
        if self.last_seq >= u64::MAX - 1 {
            return Err(StoreError::SequencesExhausted {
                dir: self.dir.clone(),
            });
        }
        let seq = self.last_seq + 1;
        self.roll_if_needed(seq)?;
        let segment = self
            .segments
            .last_mut()
            .expect("roll_if_needed leaves an active segment");
        let start = self.wbuf.len();
        record::encode(
            &mut self.wbuf,
            &Record::Message {
                ts_delta: timestamp.wrapping_sub(segment.last_ts),
                subject,
                headers,
                payload,
            },
        );
        let len = self.wbuf.len() - start;

        let entry = IndexEntry {
            offset: u32::try_from(segment.len).expect("segments are far smaller than 4 GiB"),
            len: len as u32,
            ts: timestamp,
        };
        if let Some(index) = segment.index.as_mut() {
            index.entries.push(entry);
        }
        segment.len += len as u64;
        segment.next_seq = seq + 1;
        segment.last_ts = timestamp;
        self.last_seq = seq;
        self.msgs += 1;
        self.bytes += len as u64;
        if self.wbuf.len() >= WRITE_BUFFER {
            self.flush()?;
        }
        self.after_write()?;
        self.apply_size_limits()?;
        Ok(seq)
    }

    /// Returns the message with this sequence, unless it was removed
    pub fn get(&mut self, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
        if seq < self.first_seq || seq > self.last_seq || self.deleted.contains(&seq) {
            return Ok(None);
        }
        let Some(i) = self.segment_of(seq) else {
            return Ok(None);
        };
        let entry = self.entry(i, seq)?;
        let data = self.record_bytes(i, entry)?;
        match record::decode(&data) {
            Decoded::Record(
                Record::Message {
                    subject,
                    headers,
                    payload,
                    ..
                },
                _,
            ) => Ok(Some(StoredMessage {
                seq,
                timestamp: entry.ts,
                subject: data.slice_ref(subject),
                headers: headers.map(|h| data.slice_ref(h)),
                payload: data.slice_ref(payload),
            })),
            _ => Err(StoreError::Corrupt {
                path: self.segments[i].path.clone(),
                offset: u64::from(entry.offset),
            }),
        }
    }

    /// The encoded record at `entry` of segment `i`
    fn record_bytes(&mut self, i: usize, entry: IndexEntry) -> Result<Bytes, StoreError> {
        let segment = &self.segments[i];
        let start = u64::from(entry.offset);
        let end = start + u64::from(entry.len);

        // Not yet written: still in the write buffer of the active segment.
        let active = i + 1 == self.segments.len();
        let written = if active {
            segment.len - self.wbuf.len() as u64
        } else {
            segment.len
        };
        if active && start >= written {
            let from = (start - written) as usize;
            return Ok(Bytes::copy_from_slice(
                &self.wbuf[from..from + entry.len as usize],
            ));
        }

        if let Some(cache) = &self.read_cache {
            if cache.first_seq == segment.first_seq
                && start >= cache.offset
                && end <= cache.offset + cache.data.len() as u64
            {
                let from = (start - cache.offset) as usize;
                return Ok(cache.data.slice(from..from + entry.len as usize));
            }
        }

        let index = segment.index.as_ref().expect("entry() loads the index");
        let want = (entry.len as usize)
            .max(READ_BLOCK)
            .min((written - start) as usize);
        let mut buf = vec![0u8; want];
        let mut filled = 0;
        while filled < want {
            match read_at(&index.file, &mut buf[filled..], start + filled as u64) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e).ctx("read", &segment.path),
            }
        }
        if filled < entry.len as usize {
            return Err(StoreError::Corrupt {
                path: segment.path.clone(),
                offset: start,
            });
        }
        buf.truncate(filled);
        let data = Bytes::from(buf);
        let record = data.slice(..entry.len as usize);
        self.read_cache = Some(ReadCache {
            first_seq: segment.first_seq,
            offset: start,
            data,
        });
        Ok(record)
    }

    /// Whether the message with this sequence is stored
    pub fn contains(&self, seq: u64) -> bool {
        seq >= self.first_seq
            && seq <= self.last_seq
            && !self.deleted.contains(&seq)
            && self.segment_of(seq).is_some()
    }

    /// Sequences between the first and the last that hold no message
    pub fn num_deleted(&self) -> u64 {
        if self.msgs == 0 {
            return 0;
        }
        (self.last_seq + 1 - self.first_seq).saturating_sub(self.msgs)
    }

    /// Uses up one sequence number without storing a message, as an
    /// interest stream does for a message nobody is interested in
    pub fn skip_msg(&mut self, timestamp: i64) -> Result<u64, StoreError> {
        let seq = self.append(b"", None, b"", timestamp)?;
        self.delete(seq)?;
        Ok(seq)
    }

    /// The number of stored messages with a sequence of at least `seq`,
    /// without reading any of them
    pub fn count_from(&self, seq: u64) -> u64 {
        let from = seq.max(self.first_seq);
        if from > self.last_seq || self.msgs == 0 {
            return 0;
        }
        if from == self.first_seq {
            return self.msgs;
        }
        let held: u64 = self
            .segments
            .iter()
            .map(|s| s.next_seq.saturating_sub(s.first_seq.max(from)))
            .sum();
        held.saturating_sub(self.deleted.range(from..).count() as u64)
    }

    /// Returns the first stored message with a sequence of at least `seq`
    pub fn next_from(&mut self, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
        let mut seq = seq.max(self.first_seq);
        while seq <= self.last_seq {
            if self.segment_of(seq).is_none() {
                seq = self.next_segment_start(seq);
                continue;
            }
            if let Some(msg) = self.get(seq)? {
                return Ok(Some(msg));
            }
            seq = self.after_gap(seq + 1);
        }
        Ok(None)
    }

    /// The first sequence of the first segment after `seq`, or `u64::MAX`
    fn next_segment_start(&self, seq: u64) -> u64 {
        let i = self.segments.partition_point(|s| s.first_seq <= seq);
        self.segments.get(i).map_or(u64::MAX, |s| s.first_seq)
    }

    /// Returns the sequence of the first message stored at or after `timestamp`
    pub fn seq_at_time(&mut self, timestamp: i64) -> Result<Option<u64>, StoreError> {
        for i in 0..self.segments.len() {
            if self.segments[i].last_ts < timestamp || self.segments[i].next_seq <= self.first_seq {
                continue;
            }
            self.load_index(i)?;
            let segment = &self.segments[i];
            let entries = &segment
                .index
                .as_ref()
                .expect("index was just loaded")
                .entries;
            let start = entries.partition_point(|e| e.ts < timestamp);
            let found = (start..entries.len())
                .map(|k| segment.first_seq + k as u64)
                .find(|seq| *seq >= self.first_seq && !self.deleted.contains(seq));
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Returns the newest message on exactly this subject
    pub fn last_for_subject(
        &mut self,
        subject: &[u8],
    ) -> Result<Option<StoredMessage>, StoreError> {
        let mut seq = self.last_seq;
        while seq >= self.first_seq && seq > 0 {
            if self.segment_of(seq).is_none() {
                // Skip to the last message of an earlier segment, if any.
                let i = self.segments.partition_point(|s| s.first_seq <= seq);
                match self.segments[..i]
                    .iter()
                    .rev()
                    .find(|s| s.next_seq > s.first_seq)
                {
                    Some(segment) => {
                        seq = segment.next_seq - 1;
                        continue;
                    }
                    None => break,
                }
            }
            if let Some(msg) = self.get(seq)? {
                if msg.subject == subject {
                    return Ok(Some(msg));
                }
            }
            seq -= 1;
        }
        Ok(None)
    }

    /// Removes one message; returns `false` if it was not stored
    pub fn delete(&mut self, seq: u64) -> Result<bool, StoreError> {
        if seq < self.first_seq
            || seq > self.last_seq
            || self.deleted.contains(&seq)
            || self.segment_of(seq).is_none()
        {
            return Ok(false);
        }
        self.roll_if_needed(self.last_seq + 1)?;
        let start = self.wbuf.len();
        record::encode(&mut self.wbuf, &Record::Delete { seq });
        let segment = self
            .segments
            .last_mut()
            .expect("roll_if_needed leaves an active segment");
        segment.len += (self.wbuf.len() - start) as u64;
        self.forget(seq)?;
        self.after_write()?;
        self.drop_consumed_segments()?;
        Ok(true)
    }

    /// Removes every message; sequence numbers continue from where they were
    pub fn purge(&mut self) -> Result<u64, StoreError> {
        self.purge_to(self.last_seq + 1)
    }

    /// Removes every message, and continues numbering at `next_seq` if that
    /// is beyond the last sequence
    pub fn purge_to(&mut self, next_seq: u64) -> Result<u64, StoreError> {
        let purged = self.msgs;
        let next_seq = next_seq.max(self.last_seq + 1);
        // Record the new start before removing files, so a crash in between
        // cannot bring the purged messages back.
        self.write_head(next_seq)?;
        self.wbuf.clear();
        self.writer = None;
        self.unsynced.clear();
        self.read_cache = None;
        for segment in self.segments.drain(..) {
            std::fs::remove_file(&segment.path).ctx("remove", &segment.path)?;
        }
        sync_dir(&self.dir)?;
        self.last_seq = next_seq - 1;
        self.first_seq = next_seq;
        self.deleted.clear();
        self.cached.clear();
        self.msgs = 0;
        self.bytes = 0;
        Ok(purged)
    }

    /// Removes every message before `seq`; returns how many were removed
    pub fn purge_before(&mut self, seq: u64) -> Result<u64, StoreError> {
        if seq > self.last_seq {
            return self.purge();
        }
        if seq <= self.first_seq {
            return Ok(0);
        }
        let before = self.msgs;
        self.write_head(seq)?;
        while self.first_seq < seq {
            self.remove_first()?;
        }
        self.skip_dead_front();
        self.drop_consumed_segments()?;
        Ok(before - self.msgs)
    }

    /// Continues numbering at `next_seq`, leaving the sequences in between
    /// unused, as a mirror does for messages its origin no longer holds
    pub fn skip_to(&mut self, next_seq: u64) -> Result<(), StoreError> {
        if next_seq <= self.last_seq + 1 {
            return Ok(());
        }
        if self.msgs == 0 {
            self.purge_to(next_seq)?;
            return Ok(());
        }
        // A new segment named after `next_seq` leaves a gap that costs
        // nothing, however long it is.
        self.start_segment(next_seq)?;
        self.last_seq = next_seq - 1;
        Ok(())
    }

    fn write_head(&self, first_seq: u64) -> Result<(), StoreError> {
        let json = serde_json::to_vec(&Head { first_seq }).expect("Head serializes");
        let path = self.dir.join(HEAD_FILE);
        write_atomically(&path, &json).ctx("write", &path)?;
        Ok(())
    }

    /// Removes messages older than `max_age`; call it periodically
    pub fn expire(&mut self, now: i64) -> Result<(), StoreError> {
        self.apply_limits(now)
    }

    /// Writes buffered data to disk and waits for it
    pub fn sync(&mut self) -> Result<(), StoreError> {
        if let Some(work) = self.take_sync_work()? {
            work.run()?;
        }
        Ok(())
    }

    fn after_write(&mut self) -> Result<(), StoreError> {
        self.dirty = true;
        match self.config.sync {
            SyncPolicy::Always => self.sync(),
            SyncPolicy::Interval(every) if self.last_sync.elapsed() >= every => self.sync(),
            SyncPolicy::Interval(_) | SyncPolicy::Never => Ok(()),
        }
    }

    fn roll_if_needed(&mut self, next_seq: u64) -> Result<(), StoreError> {
        // A segment holding only delete records is never closed: the next
        // segment would be named after the same sequence.
        let full = self
            .segments
            .last()
            .is_none_or(|s| s.len >= self.config.segment_size && s.next_seq > s.first_seq);
        if !full {
            if self.writer.is_none() {
                let path = &self.segments.last().expect("not full, so it exists").path;
                self.writer = Some(
                    OpenOptions::new()
                        .append(true)
                        .open(path)
                        .ctx("open", path)?,
                );
            }
            return Ok(());
        }
        self.start_segment(next_seq)
    }

    /// Closes the active segment and starts a new one at `next_seq`
    fn start_segment(&mut self, next_seq: u64) -> Result<(), StoreError> {
        // The closed segment is synced with the next sync, not now: waiting
        // for the disk here would hold up every publish.
        self.flush()?;
        if let (Some(previous), Some(writer)) = (self.segments.last_mut(), self.writer.take()) {
            // Its latest messages are likely to be read or deleted next
            self.cached.push_back(previous.first_seq);
            if self.dirty {
                self.unsynced.push((previous.path.clone(), writer));
            }
        } else if let Some(previous) = self.segments.last_mut() {
            previous.index = None;
        }
        self.evict_indexes(self.config.cached_segments);
        let path = self.dir.join(format!("{next_seq:020}{SEGMENT_SUFFIX}"));
        let writer = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .ctx("create", &path)?;
        self.dir_dirty = true;
        let reader = File::open(&path).ctx("open", &path)?;
        self.writer = Some(writer);
        self.segments.push(Segment {
            first_seq: next_seq,
            next_seq,
            last_ts: 0,
            len: 0,
            path,
            index: Some(SegmentIndex {
                file: reader,
                entries: Vec::new(),
            }),
        });
        Ok(())
    }

    fn apply_size_limits(&mut self) -> Result<(), StoreError> {
        while self.msgs > 0
            && self.first_seq <= self.last_seq
            && (self.config.max_msgs.is_some_and(|max| self.msgs > max)
                || self.config.max_bytes.is_some_and(|max| self.bytes > max))
        {
            self.remove_first()?;
        }
        self.drop_consumed_segments()
    }

    fn apply_limits(&mut self, now: i64) -> Result<(), StoreError> {
        self.apply_size_limits()?;
        let Some(max_age) = self.config.max_age else {
            return Ok(());
        };
        let cutoff = now.saturating_sub(i64::try_from(max_age.as_nanos()).unwrap_or(i64::MAX));
        while self.msgs > 0 && self.first_seq <= self.last_seq {
            let seq = self.first_live_seq();
            let Some(i) = self.segment_of(seq) else {
                // Between segments, in a damaged store: nothing is stored
                // there, so move past the gap without removing a message.
                while self.deleted.remove(&self.first_seq) {
                    self.first_seq += 1;
                }
                self.first_seq = self.next_segment_start(seq).min(self.last_seq + 1);
                continue;
            };
            if self.entry(i, seq)?.ts >= cutoff {
                break;
            }
            self.remove_first()?;
        }
        self.drop_consumed_segments()
    }

    fn first_live_seq(&self) -> u64 {
        let mut seq = self.first_seq;
        while self.deleted.contains(&seq) {
            seq += 1;
        }
        self.after_gap(seq)
    }

    /// `seq`, or the first sequence after it that a segment can hold
    fn after_gap(&self, seq: u64) -> u64 {
        if seq > self.last_seq || self.segment_of(seq).is_some() {
            return seq;
        }
        let i = self.segments.partition_point(|s| s.first_seq <= seq);
        self.segments[i..]
            .iter()
            .find(|s| s.next_seq > s.first_seq)
            .map_or(self.last_seq + 1, |s| s.first_seq)
    }

    /// The sequences after `first_seq` that hold no message, up to `max` of them
    pub fn deleted_seqs(&self, max: usize) -> Vec<u64> {
        let mut missing: Vec<u64> = self
            .deleted
            .range(self.first_seq..)
            .copied()
            .take(max)
            .collect();
        // Sequences skipped between segments are not in `deleted`.
        for pair in self.segments.windows(2) {
            let gap = pair[0].next_seq.max(self.first_seq)..pair[1].first_seq;
            missing.extend(gap.take(max));
        }
        missing.sort_unstable();
        missing.dedup();
        missing.truncate(max);
        missing
    }

    /// Moves `first_seq` past deleted messages and unused sequences
    fn skip_dead_front(&mut self) {
        loop {
            if self.deleted.remove(&self.first_seq) {
                self.first_seq += 1;
                continue;
            }
            let next = self.after_gap(self.first_seq);
            if next == self.first_seq {
                break;
            }
            self.first_seq = next;
        }
    }

    /// Moves the start of the stream past its oldest message
    fn remove_first(&mut self) -> Result<(), StoreError> {
        self.skip_dead_front();
        if self.first_seq > self.last_seq {
            return Ok(());
        }
        let seq = self.first_seq;
        if let Some(i) = self.segment_of(seq) {
            let len = self.entry(i, seq)?.len;
            self.msgs -= 1;
            self.bytes -= u64::from(len);
        }
        self.first_seq += 1;
        self.skip_dead_front();
        Ok(())
    }

    /// Takes a message out of the counts and marks it deleted
    fn forget(&mut self, seq: u64) -> Result<(), StoreError> {
        if seq < self.first_seq || seq > self.last_seq || self.deleted.contains(&seq) {
            return Ok(());
        }
        let Some(i) = self.segment_of(seq) else {
            return Ok(());
        };
        let len = self.entry(i, seq)?.len;
        self.msgs -= 1;
        self.bytes -= u64::from(len);
        if seq == self.first_seq {
            self.first_seq += 1;
            self.skip_dead_front();
        } else {
            self.deleted.insert(seq);
        }
        Ok(())
    }

    /// Removes segment files whose messages are all gone, except the active one
    fn drop_consumed_segments(&mut self) -> Result<(), StoreError> {
        while self.segments.len() > 1 && self.segments[0].next_seq <= self.first_seq {
            let segment = self.segments.remove(0);
            self.cached.retain(|s| *s != segment.first_seq);
            self.unsynced.retain(|(path, _)| *path != segment.path);
            if self
                .read_cache
                .as_ref()
                .is_some_and(|c| c.first_seq == segment.first_seq)
            {
                self.read_cache = None;
            }
            std::fs::remove_file(&segment.path).ctx("remove", &segment.path)?;
            // A removal undone by a power cut is harmless: the limits that
            // removed the segment are applied again on open.
            self.dir_dirty = true;
        }
        Ok(())
    }

    fn segment_of(&self, seq: u64) -> Option<usize> {
        let i = self
            .segments
            .partition_point(|s| s.first_seq <= seq)
            .checked_sub(1)?;
        (seq < self.segments[i].next_seq).then_some(i)
    }

    fn entry(&mut self, i: usize, seq: u64) -> Result<IndexEntry, StoreError> {
        self.load_index(i)?;
        let segment = &self.segments[i];
        let index = segment.index.as_ref().expect("index was just loaded");
        let k = usize::try_from(seq - segment.first_seq).expect("segment offsets fit in usize");
        index
            .entries
            .get(k)
            .copied()
            .ok_or_else(|| StoreError::Corrupt {
                path: segment.path.clone(),
                offset: 0,
            })
    }

    /// Drops the indexes loaded first until at most `keep` are left
    fn evict_indexes(&mut self, keep: usize) {
        while self.cached.len() > keep {
            let evict = self.cached.pop_front();
            if let Some(s) = self
                .segments
                .iter_mut()
                .find(|s| Some(s.first_seq) == evict)
            {
                s.index = None;
            }
        }
    }

    fn load_index(&mut self, i: usize) -> Result<(), StoreError> {
        if self.segments[i].index.is_some() {
            return Ok(());
        }
        let first_seq = self.segments[i].first_seq;
        self.evict_indexes(self.config.cached_segments.saturating_sub(1));
        let path = self.segments[i].path.clone();
        let scan = scan_segment(&path, false)?;
        self.segments[i].index = Some(SegmentIndex {
            file: File::open(&path).ctx("open", &path)?,
            entries: scan.entries,
        });
        if i + 1 != self.segments.len() {
            self.cached.push_back(first_seq);
        }
        Ok(())
    }
}

struct Scan {
    entries: Vec<IndexEntry>,
    tombstones: Vec<u64>,
    last_ts: i64,
    len: u64,
}

/// Reads a segment, truncating a torn write at the end of the active segment
fn scan_segment(path: &Utf8Path, is_last: bool) -> Result<Scan, StoreError> {
    let data = std::fs::read(path).ctx("read", path)?;
    let mut scan = Scan {
        entries: Vec::new(),
        tombstones: Vec::new(),
        last_ts: 0,
        len: 0,
    };
    let mut offset = 0usize;
    while offset < data.len() {
        match record::decode(&data[offset..]) {
            Decoded::Record(record, len) => {
                match record {
                    Record::Message { ts_delta, .. } => {
                        // As appended: the difference may wrap around.
                        scan.last_ts = scan.last_ts.wrapping_add(ts_delta);
                        scan.entries.push(IndexEntry {
                            offset: offset as u32,
                            len: len as u32,
                            ts: scan.last_ts,
                        });
                    }
                    Record::Delete { seq } => scan.tombstones.push(seq),
                }
                offset += len;
            }
            Decoded::Incomplete | Decoded::Corrupt if is_last => {
                // The process stopped in the middle of a write. Everything
                // after the last complete record was never acknowledged.
                warn!(
                    "Truncating {path} at offset {offset} after an incomplete write ({} bytes discarded)",
                    data.len() - offset
                );
                let file = OpenOptions::new()
                    .write(true)
                    .open(path)
                    .ctx("open", path)?;
                file.set_len(offset as u64).ctx("truncate", path)?;
                file.sync_all().ctx("sync", path)?;
                break;
            }
            Decoded::Incomplete | Decoded::Corrupt => {
                return Err(StoreError::Corrupt {
                    path: path.to_owned(),
                    offset: offset as u64,
                })
            }
        }
    }
    scan.len = offset as u64;
    Ok(scan)
}

fn read_head(dir: &Utf8Path) -> Result<Option<Head>, StoreError> {
    let path = dir.join(HEAD_FILE);
    match std::fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data)
            .map(Some)
            .map_err(|source| StoreError::Head {
                dir: dir.to_owned(),
                source,
            }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).ctx("read", &path),
    }
}

/// Makes file creations and removals in `dir` durable
fn sync_dir(dir: &Utf8Path) -> Result<(), StoreError> {
    crate::files::sync_dir(dir).ctx("sync", dir)
}

pub fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests;
