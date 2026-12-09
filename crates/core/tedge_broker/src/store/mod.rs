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
use std::os::unix::fs::FileExt;
use std::time::Duration;
use std::time::Instant;
use tracing::warn;

const SEGMENT_SUFFIX: &str = ".seg";
const HEAD_FILE: &str = "head.json";
/// Indexes of segments other than the one being written that are kept in
/// memory; reading past them loads the next one from disk
const CACHED_SEGMENTS: usize = 2;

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
    pub sync: SyncPolicy,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig {
            max_msgs: None,
            max_bytes: None,
            max_age: None,
            segment_size: 1024 * 1024,
            sync: SyncPolicy::Interval(Duration::from_secs(1)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub seq: u64,
    /// Nanoseconds since the Unix epoch
    pub timestamp: i64,
    pub subject: Vec<u8>,
    pub headers: Option<Vec<u8>>,
    pub payload: Vec<u8>,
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

    #[error(transparent)]
    AtomicWrite(#[from] tedge_utils::fs::AtomFileError),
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
    dirty: bool,
    last_sync: Instant,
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
            dirty: false,
            last_sync: Instant::now(),
        };

        let count = names.len();
        let mut tombstones = Vec::new();
        for (i, (first_seq, path)) in names.into_iter().enumerate() {
            let is_last = i + 1 == count;
            let scan = scan_segment(&path, is_last)?;
            tombstones.extend(scan.tombstones);
            store.msgs += scan.entries.len() as u64;
            store.bytes += scan.entries.iter().map(|e| u64::from(e.len)).sum::<u64>();
            let next_seq = first_seq + scan.entries.len() as u64;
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
            store.remove_first()?;
        }
        store.first_seq = store.first_seq.max(purged_to);
        for seq in tombstones {
            store.forget(seq)?;
        }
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

    /// Changes limits and sync policy, removing messages the new limits exclude
    pub fn reconfigure(&mut self, config: StoreConfig) -> Result<(), StoreError> {
        self.config = config;
        self.apply_limits(now_nanos())
    }

    /// Whether data was written since the last sync
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Appends a message and returns its sequence number
    pub fn append(
        &mut self,
        subject: &[u8],
        headers: Option<&[u8]>,
        payload: &[u8],
        timestamp: i64,
    ) -> Result<u64, StoreError> {
        let seq = self.last_seq + 1;
        self.roll_if_needed(seq)?;
        let segment = self
            .segments
            .last_mut()
            .expect("roll_if_needed leaves an active segment");
        let mut buf = Vec::with_capacity(subject.len() + payload.len() + 16);
        record::encode(
            &mut buf,
            &Record::Message {
                ts_delta: timestamp - segment.last_ts,
                subject,
                headers,
                payload,
            },
        );
        let writer = self
            .writer
            .as_mut()
            .expect("roll_if_needed opens the writer");
        writer.write_all(&buf).ctx("write", &segment.path)?;

        let entry = IndexEntry {
            offset: u32::try_from(segment.len).expect("segments are far smaller than 4 GiB"),
            len: buf.len() as u32,
            ts: timestamp,
        };
        if let Some(index) = segment.index.as_mut() {
            index.entries.push(entry);
        }
        segment.len += buf.len() as u64;
        segment.next_seq = seq + 1;
        segment.last_ts = timestamp;
        self.last_seq = seq;
        self.msgs += 1;
        self.bytes += buf.len() as u64;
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
        let segment = &self.segments[i];
        let index = segment.index.as_ref().expect("entry() loads the index");
        let mut buf = vec![0u8; entry.len as usize];
        index
            .file
            .read_exact_at(&mut buf, u64::from(entry.offset))
            .ctx("read", &segment.path)?;
        match record::decode(&buf) {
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
                subject: subject.to_vec(),
                headers: headers.map(<[u8]>::to_vec),
                payload: payload.to_vec(),
            })),
            _ => Err(StoreError::Corrupt {
                path: segment.path.clone(),
                offset: u64::from(entry.offset),
            }),
        }
    }

    /// Returns the first stored message with a sequence of at least `seq`
    pub fn next_from(&mut self, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
        let mut seq = seq.max(self.first_seq);
        while seq <= self.last_seq {
            if let Some(msg) = self.get(seq)? {
                return Ok(Some(msg));
            }
            seq += 1;
        }
        Ok(None)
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
        if seq < self.first_seq || seq > self.last_seq || self.deleted.contains(&seq) {
            return Ok(false);
        }
        self.roll_if_needed(self.last_seq + 1)?;
        let mut buf = Vec::with_capacity(16);
        record::encode(&mut buf, &Record::Delete { seq });
        let segment = self
            .segments
            .last_mut()
            .expect("roll_if_needed leaves an active segment");
        let writer = self
            .writer
            .as_mut()
            .expect("roll_if_needed opens the writer");
        writer.write_all(&buf).ctx("write", &segment.path)?;
        segment.len += buf.len() as u64;
        self.forget(seq)?;
        self.after_write()?;
        self.drop_consumed_segments()?;
        Ok(true)
    }

    /// Removes every message; sequence numbers continue from where they were
    pub fn purge(&mut self) -> Result<u64, StoreError> {
        let purged = self.msgs;
        // Record the new start before removing files, so a crash in between
        // cannot bring the purged messages back.
        let head = Head {
            first_seq: self.last_seq + 1,
        };
        let json = serde_json::to_vec(&head).expect("Head serializes");
        tedge_utils::fs::atomically_write_file_sync(self.dir.join(HEAD_FILE), json.as_slice())?;
        self.writer = None;
        for segment in self.segments.drain(..) {
            std::fs::remove_file(&segment.path).ctx("remove", &segment.path)?;
        }
        sync_dir(&self.dir)?;
        self.first_seq = self.last_seq + 1;
        self.deleted.clear();
        self.cached.clear();
        self.msgs = 0;
        self.bytes = 0;
        Ok(purged)
    }

    /// Removes messages older than `max_age`; call it periodically
    pub fn expire(&mut self, now: i64) -> Result<(), StoreError> {
        self.apply_limits(now)
    }

    /// Writes buffered data to disk
    pub fn sync(&mut self) -> Result<(), StoreError> {
        if let (Some(writer), Some(segment)) = (&self.writer, self.segments.last()) {
            writer.sync_data().ctx("sync", &segment.path)?;
        }
        self.dirty = false;
        self.last_sync = Instant::now();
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
        if self.dirty {
            self.sync()?;
        }
        if let Some(previous) = self.segments.last_mut() {
            previous.index = None;
        }
        let path = self.dir.join(format!("{next_seq:020}{SEGMENT_SUFFIX}"));
        let writer = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .ctx("create", &path)?;
        sync_dir(&self.dir)?;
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
        while self.msgs > 0 {
            let seq = self.first_live_seq();
            let i = self
                .segment_of(seq)
                .expect("live messages are in a segment");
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
        seq
    }

    /// Moves the start of the stream past its oldest message
    fn remove_first(&mut self) -> Result<(), StoreError> {
        while self.deleted.remove(&self.first_seq) {
            self.first_seq += 1;
        }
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
            while self.deleted.remove(&self.first_seq) {
                self.first_seq += 1;
            }
        } else {
            self.deleted.insert(seq);
        }
        Ok(())
    }

    /// Removes segment files whose messages are all gone, except the active one
    fn drop_consumed_segments(&mut self) -> Result<(), StoreError> {
        let mut removed = false;
        while self.segments.len() > 1 && self.segments[0].next_seq <= self.first_seq {
            let segment = self.segments.remove(0);
            self.cached.retain(|s| *s != segment.first_seq);
            std::fs::remove_file(&segment.path).ctx("remove", &segment.path)?;
            removed = true;
        }
        if removed {
            sync_dir(&self.dir)?;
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

    fn load_index(&mut self, i: usize) -> Result<(), StoreError> {
        if self.segments[i].index.is_some() {
            return Ok(());
        }
        let first_seq = self.segments[i].first_seq;
        if self.cached.len() >= CACHED_SEGMENTS {
            if let Some(evict) = self.cached.pop_front() {
                let last = self.segments.len() - 1;
                if let Some(s) = self.segments[..last]
                    .iter_mut()
                    .find(|s| s.first_seq == evict)
                {
                    s.index = None;
                }
            }
        }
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
                        scan.last_ts += ts_delta;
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
    File::open(dir).and_then(|d| d.sync_all()).ctx("sync", dir)
}

pub fn now_nanos() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_nanos()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests;
