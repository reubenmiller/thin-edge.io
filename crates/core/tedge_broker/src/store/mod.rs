//! Persistent message store for one stream
//!
//! Messages are appended to segment files named after the sequence of their
//! first message (`00000000000000000001.seg`). The last segment is the only
//! one written to; when it reaches the configured size a new one is started.
//! Old messages are removed from the front, whole segments at a time on disk.
//! A segment further back whose messages are all deleted is removed too, and
//! one with few left is rewritten without the deleted ones, so that the files
//! stay in proportion to what is stored.
//!
//! What survives a restart:
//! - every appended message up to the last completed write (a write cut
//!   short by a crash is truncated on open);
//! - explicit deletes, written as delete records;
//! - purges, recorded in `head.json` before segments are removed.
//!
//! Removal by limits (`max_msgs`, `max_bytes`, `max_age`) is not written
//! down, as the limits are applied again when the store is opened. That no
//! longer removes the same messages once others are deleted or a limit is
//! raised, so it is written down before that.
//!
//! A write that fails, such as on a full disk, leaves nothing behind in the
//! file: what it was to write stays in memory, and the next write tries again.
//! Damage to a file costs the messages it hits, not the rest of the store. A
//! segment that cannot be read at all when the store is opened is renamed, to
//! `00000000000000000001.seg.damaged`, and not used again.
//!
//! The API is synchronous. The broker calls it from a blocking task, never
//! directly from async code.

mod consumer;
mod ramlog;
mod record;
mod seqset;

pub use consumer::ConsumerState;
pub use consumer::ConsumerStateError;
pub(crate) use ramlog::encode as encode_ram_record;
pub(crate) use ramlog::At;
pub(crate) use ramlog::Cache;
pub(crate) use ramlog::RamLog;

use crate::files::create_private_dir;
use crate::files::is_unreadable;
use crate::files::private;
use crate::files::read_at;
use crate::files::write_atomically;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use record::Decoded;
use record::Record;
use seqset::SeqSet;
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
use tracing::debug;
use tracing::error;
use tracing::warn;

const SEGMENT_SUFFIX: &str = ".seg";
const HEAD_FILE: &str = "head.json";
/// Timestamps before 2001 are those of a device without a real-time clock,
/// until its time is set
const CLOCK_IS_SET: i64 = 1_000_000_000_000_000_000;
/// Appends are collected in memory up to this size, then written with one call
const WRITE_BUFFER: usize = 64 * 1024;
/// Reads fetch at least this much, so replaying consecutive messages takes
/// one read per block instead of one per message
const READ_BLOCK: usize = 64 * 1024;
/// A segment with less than one part in `SPARSE` left is rewritten without its
/// deleted messages, if that frees at least `COMPACT_MIN` bytes. Each rewrite
/// leaves at most a quarter, so all of a segment's together write a third of it
const SPARSE: u64 = 4;
const COMPACT_MIN: u64 = 8 * 1024;
/// Up to so many messages that the limits removed are written down one by one,
/// and more of them as a new start of the stream, which writes a file of its own
const MAX_LIMITED: usize = 256;
/// More sequences than any segment holds: a damaged count could claim more
const MAX_SEGMENT_SEQS: u64 = 1 << 20;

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

    #[error("{path} was written by a later version")]
    Newer { path: Utf8PathBuf },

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
    /// The latest one, which is another if the clock went back
    max_ts: i64,
    len: u64,
    /// How many of its messages are still stored, and their bytes
    msgs: u64,
    live: u64,
    /// Rewritten once no more than this is live, after an earlier rewrite
    compact_at: u64,
    path: Utf8PathBuf,
    index: Option<SegmentIndex>,
}

/// A segment taken out of the store, whose file is removed with the next sync:
/// the delete records that outlive it have to be on disk first
struct Retired {
    first_seq: u64,
    last_seq: u64,
    path: Utf8PathBuf,
    /// The sync that removes the file
    mark: Option<u64>,
}

struct SegmentIndex {
    file: File,
    /// One entry per sequence, starting at `first_seq`; of length 0 where
    /// there is no message any more
    entries: Vec<IndexEntry>,
}

#[derive(Clone, Copy)]
struct IndexEntry {
    offset: u32,
    len: u32,
    ts: i64,
}

/// A message in the store, known by an owner that deletes it later: with its
/// size at hand, that takes no look at the segment it is in, which would mean
/// reading all of it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stored {
    pub seq: u64,
    len: u32,
}

pub struct StreamStore {
    dir: Utf8PathBuf,
    config: StoreConfig,
    segments: Vec<Segment>,
    writer: Option<File>,
    first_seq: u64,
    last_seq: u64,
    /// Everything before it is gone, as `head.json` says
    head: u64,
    /// Sequences after `first_seq` whose message is gone, while their segment
    /// is still there
    deleted: SeqSet,
    /// Those of them that the segment itself says are gone, with no need of a
    /// delete record
    skipped: SeqSet,
    /// Messages in the oldest segments that the limits removed, which is not
    /// written down
    limited: SeqSet,
    msgs: u64,
    bytes: u64,
    /// First sequences of the non-active segments whose index is loaded
    cached: VecDeque<u64>,
    /// Records appended to the active segment but not yet written to it
    wbuf: Vec<u8>,
    /// Part of a failed write may still be at the end of the active segment
    torn: bool,
    read_cache: Option<ReadCache>,
    /// Data was written to the active segment since its last sync
    dirty: bool,
    /// Closed segments written to since their last sync
    unsynced: Vec<(Utf8PathBuf, File)>,
    retired: Vec<Retired>,
    /// Segment files were created or removed since the directory's last sync
    dir_dirty: bool,
    last_sync: Instant,
    /// Number of the last `SyncWork` taken
    sync_taken: u64,
    /// Which `SyncWork`s are done, updated by whichever thread runs them
    synced: Arc<Mutex<SyncProgress>>,
    /// The segment whose damage was logged last
    damaged: Option<u64>,
    watch: Watch,
    /// The size of the last message appended
    last_len: u32,
}

/// The messages that the owner wants to know about when the limits remove them
struct Watch {
    from: u64,
    subjects_from: u64,
    removed: Removed,
}

/// The messages that the limits removed, of those the owner watches
#[derive(Default)]
pub struct Removed {
    /// Their sequences, and their subjects if asked for
    pub messages: Vec<(u64, Option<Bytes>)>,
    /// There were more, which are not listed
    pub more: bool,
}

/// More removed messages than this are not listed one by one
const MAX_REMOVED: usize = 1024;

/// `SyncWork`s are numbered as they are taken, and may complete out of order
#[derive(Default)]
struct SyncProgress {
    /// Every `SyncWork` up to this one is done
    done_through: u64,
    /// Done ones beyond `done_through`
    done_later: BTreeSet<u64>,
    /// What failed, for the next `SyncWork` to try again. A write that the
    /// disk refused is not on disk because a later `fsync` succeeds, but
    /// nothing better can be done than to tell, and to go on
    failed: Vec<SyncWork>,
    /// The store is closed: another one may have files of the same names
    closed: bool,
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
    /// Files to remove once those are synced
    remove: Vec<Utf8PathBuf>,
    dir: Option<Utf8PathBuf>,
    /// Its number, and those of failed ones it takes over
    numbers: Vec<u64>,
    synced: Arc<Mutex<SyncProgress>>,
}

impl SyncWork {
    /// Runs it. If it fails, what was to be synced does not count as synced,
    /// and the next `SyncWork` taken from the store tries again.
    pub fn run(self) -> Result<(), StoreError> {
        let result = self.sync();
        let synced = self.synced.clone();
        let mut progress = synced.lock().unwrap_or_else(|e| e.into_inner());
        match result {
            Ok(()) => self.numbers.iter().for_each(|n| progress.done(*n)),
            Err(_) => progress.failed.push(self),
        }
        result
    }

    fn sync(&self) -> Result<(), StoreError> {
        for (path, file) in &self.files {
            file.sync_data().ctx("sync", path)?;
        }
        // Held meanwhile, so that the store is not closed in between
        let progress = self.synced.lock().unwrap_or_else(|e| e.into_inner());
        if progress.closed {
            return Ok(());
        }
        for path in &self.remove {
            remove_file(path)?;
        }
        drop(progress);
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
        self.progress().closed = true;
    }
}

impl StreamStore {
    /// Opens the store in `dir`, creating it if needed and recovering from a crash
    pub fn open(dir: &Utf8Path, config: StoreConfig) -> Result<Self, StoreError> {
        create_private_dir(dir).ctx("create", dir)?;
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
            head: purged_to,
            deleted: SeqSet::default(),
            skipped: SeqSet::default(),
            limited: SeqSet::default(),
            msgs: 0,
            bytes: 0,
            cached: VecDeque::new(),
            wbuf: Vec::new(),
            torn: false,
            read_cache: None,
            dirty: false,
            unsynced: Vec::new(),
            retired: Vec::new(),
            dir_dirty: false,
            last_sync: Instant::now(),
            sync_taken: 0,
            synced: Arc::new(Mutex::new(SyncProgress::default())),
            damaged: None,
            watch: Watch {
                from: u64::MAX,
                subjects_from: u64::MAX,
                removed: Removed::default(),
            },
            last_len: 0,
        };

        // From the newest to the oldest, as a delete record comes after the
        // message it deletes: each file is read once, however many deletes
        let mut deletes = SeqSet::default();
        for (first_seq, path) in names.into_iter().rev() {
            if first_seq == 0 {
                warn!("Ignoring {path}: sequence numbers start at 1");
                continue;
            }
            let following = store.segments.last().map(|s: &Segment| s.first_seq);
            let is_last = following.is_none();
            let mut scan = match scan_segment(&path, is_last, true) {
                Err(StoreError::Io {
                    action: "read",
                    source,
                    ..
                }) if is_unreadable(&source) => {
                    // Out of the way: a new segment may get its name
                    let kept = Utf8PathBuf::from(format!("{path}.damaged"));
                    let renamed = std::fs::rename(&path, &kept);
                    error!(
                        "Stored messages are lost: {path} cannot be read ({source}){}",
                        match renamed {
                            Ok(()) => format!(". It is kept as {kept}"),
                            Err(e) => format!(", nor renamed ({e})"),
                        }
                    );
                    continue;
                }
                scan => scan?,
            };
            // Only a damaged or tampered directory has overlapping files;
            // using them whole would give two messages the same sequence.
            let room = following.unwrap_or(u64::MAX) - first_seq;
            if scan.entries.len() as u64 > room {
                warn!(
                    "Ignoring the end of {path}: its sequence numbers are taken by other segments"
                );
                scan.entries.truncate(room as usize);
            }
            for seq in scan.tombstones {
                deletes.insert(seq);
            }
            let next_seq = first_seq + scan.entries.len() as u64;
            let (mut msgs, mut live) = (0, 0);
            for (seq, entry) in (first_seq..next_seq).zip(&scan.entries) {
                if entry.len == 0 {
                    store.skipped.insert(seq);
                    store.deleted.insert(seq);
                } else if deletes.contains(seq) {
                    store.deleted.insert(seq);
                } else if seq >= purged_to {
                    msgs += 1;
                    live += u64::from(entry.len);
                }
            }
            store.msgs += msgs;
            store.bytes += live;
            store.last_seq = store.last_seq.max(next_seq - 1);
            let index = match is_last {
                true => Some(SegmentIndex {
                    file: File::open(&path).ctx("open", &path)?,
                    entries: scan.entries,
                }),
                false => None,
            };
            store.segments.push(Segment {
                first_seq,
                next_seq,
                last_ts: scan.last_ts,
                max_ts: scan.max_ts,
                len: scan.len,
                msgs,
                live,
                compact_at: u64::MAX,
                path,
                index,
            });
        }
        store.segments.reverse();

        store.last_seq = store.last_seq.max(purged_to.saturating_sub(1));
        store.first_seq = match store.segments.first() {
            Some(first) => first.first_seq.max(purged_to),
            None => store.last_seq + 1,
        };
        store.trim_deleted();
        store.skip_dead_front();
        store.drop_consumed_segments()?;
        let mut i = 1;
        while i + 1 < store.segments.len() {
            if !store.tidy_segment(i) {
                i += 1;
            }
        }
        store.apply_limits(now_nanos())?;
        Ok(store)
    }

    /// A stand-in for a full disk: a handle that refuses every write, or not
    /// any more
    #[cfg(test)]
    pub(crate) fn refuse_writes(&mut self, refuse: bool) {
        self.writer = None;
        self.open_writer().unwrap();
        if let (true, Some(segment)) = (refuse, self.segments.last()) {
            self.writer = Some(File::open(&segment.path).unwrap());
        }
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

    /// The part of that in the segments that hold this sequence and later ones
    pub fn file_bytes_from(&self, seq: u64) -> u64 {
        let later = self.segments.iter().filter(|s| s.next_seq > seq);
        later.map(|s| s.len).sum()
    }

    /// Syncs what is in the files, which a broker that crashed may not have done
    pub fn sync_files(&self) -> Result<(), StoreError> {
        for segment in &self.segments {
            let file = OpenOptions::new().write(true).open(&segment.path);
            file.and_then(|f| f.sync_all()).ctx("sync", &segment.path)?;
        }
        Ok(())
    }

    /// Changes limits and sync policy, removing messages the new limits exclude
    pub fn reconfigure(&mut self, config: StoreConfig) -> Result<(), StoreError> {
        self.record_limited()?;
        self.config = config;
        self.apply_limits(now_nanos())
    }

    /// Whether anything was written since the last sync
    pub fn is_dirty(&self) -> bool {
        !self.wbuf.is_empty() || self.has_unsynced() || !self.progress().failed.is_empty()
    }

    /// Whether anything written to the files is not yet part of a `SyncWork`
    fn has_unsynced(&self) -> bool {
        (self.dirty && self.writer.is_some())
            || !self.unsynced.is_empty()
            || self.dir_dirty
            || self.retired.iter().any(|r| r.mark.is_none())
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, SyncProgress> {
        self.synced.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Writes buffered appends to the segment file (not necessarily to disk)
    ///
    /// Call it before acknowledging appended messages: buffered appends are
    /// lost if the process dies. If it fails, they stay buffered, and the file
    /// is as it was: a part of them in the middle of it would make what is
    /// written later unreadable.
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
        let written = segment.len - self.wbuf.len() as u64;
        if self.torn {
            truncate(&segment.path, written)?;
            self.torn = false;
        }
        if let Err(e) = writer.write_all(&self.wbuf) {
            self.torn = truncate(&segment.path, written).is_err();
            return Err(e).ctx("write", &segment.path);
        }
        self.wbuf.clear();
        if self.wbuf.capacity() > 4 * WRITE_BUFFER {
            self.wbuf = Vec::new();
        }
        Ok(())
    }

    /// Takes what needs to be synced, so another thread can do it
    pub fn take_sync_work(&mut self) -> Result<Option<SyncWork>, StoreError> {
        self.flush()?;
        let mut files = Vec::new();
        if self.dirty {
            if let (Some(writer), Some(segment)) = (&self.writer, self.segments.last()) {
                files.push((
                    segment.path.clone(),
                    writer.try_clone().ctx("open", &segment.path)?,
                ));
            }
        }
        self.last_sync = Instant::now();
        let failed = std::mem::take(&mut self.progress().failed);
        if failed.is_empty() && !self.has_unsynced() {
            return Ok(None);
        }
        files.append(&mut self.unsynced);
        self.sync_taken += 1;
        let mut work = SyncWork {
            files,
            remove: Vec::new(),
            dir: self.dir_dirty.then(|| self.dir.clone()),
            numbers: vec![self.sync_taken],
            synced: self.synced.clone(),
        };
        self.dirty = false;
        self.dir_dirty = false;
        for failed in failed {
            work.files.extend(failed.files);
            work.remove.extend(failed.remove);
            work.dir = work.dir.or(failed.dir);
            work.numbers.extend(failed.numbers);
        }
        let done = self.progress().done_through;
        self.retired.retain(|r| r.mark.is_none_or(|m| m > done));
        for retired in self.retired.iter_mut().filter(|r| r.mark.is_none()) {
            retired.mark = Some(self.sync_taken);
            work.remove.push(retired.path.clone());
            work.dir = Some(self.dir.clone());
        }
        Ok(Some(work))
    }

    /// A mark for everything written so far: once [`Self::is_synced`] says
    /// so for it, all of that is on disk, whichever thread synced it
    pub fn sync_mark(&self) -> u64 {
        // As `take_sync_work` decides whether there is anything to sync
        self.sync_taken + u64::from(!self.wbuf.is_empty() || self.has_unsynced())
    }

    /// Whether what was written before `mark` was taken is on disk
    pub fn is_synced(&self, mark: u64) -> bool {
        self.progress().done_through >= mark
    }

    /// Appends a message and returns its sequence number
    ///
    /// Until the clock of the device is set, it gets the time of the one before
    /// it, if there is one: it would be too old for `max_age` once it is set.
    ///
    /// It fails without appending while earlier messages cannot be written and
    /// fill the buffer. A message it did append may still fail to be written:
    /// [`Self::flush`] tells.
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
        let timestamp = match self.segments.iter().rfind(|s| s.next_seq > s.first_seq) {
            Some(last) if timestamp < CLOCK_IS_SET => timestamp.max(last.last_ts),
            _ => timestamp,
        };
        if self.wbuf.len() >= WRITE_BUFFER {
            self.flush()?;
        }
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
        segment.msgs += 1;
        segment.live += len as u64;
        segment.next_seq = seq + 1;
        segment.last_ts = timestamp;
        segment.max_ts = segment.max_ts.max(timestamp);
        self.last_seq = seq;
        self.msgs += 1;
        self.bytes += len as u64;
        self.last_len = len as u32;
        if self.wbuf.len() >= WRITE_BUFFER {
            if let Err(e) = self.flush() {
                debug!("Keeping appended messages in memory for now: {e}");
            }
        }
        self.after_write()?;
        // The message is stored whether or not older ones can be removed;
        // the next append tries that again.
        if let Err(e) = self.apply_size_limits() {
            debug!("Failed to apply the limits: {e}");
        }
        Ok(seq)
    }

    /// Returns the message with this sequence, unless it was removed
    ///
    /// One that is damaged is lost: it counts as removed from then on, as it
    /// does when the store is opened again, so that it does not keep those
    /// after it from being read.
    pub fn get(&mut self, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
        if seq < self.first_seq || seq > self.last_seq || self.deleted.contains(seq) {
            return Ok(None);
        }
        let Some(i) = self.segment_of(seq) else {
            return Ok(None);
        };
        let first_seq = self.segments[i].first_seq;
        match self.read(i, seq) {
            Err(e @ StoreError::Corrupt { .. }) => {
                if self.damaged != Some(first_seq) {
                    error!("Lost message {seq}, and maybe others of the file: {e}");
                    self.damaged = Some(first_seq);
                }
                self.forget(seq, None)?;
                if seq >= self.first_seq {
                    self.skipped.insert(seq);
                }
                Ok(None)
            }
            result => result,
        }
    }

    fn read(&mut self, i: usize, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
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
            && !self.deleted.contains(seq)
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
        held.saturating_sub(self.deleted.count(from, self.last_seq))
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
            let next = self.deleted.run_end(seq + 1).unwrap_or(seq) + 1;
            seq = self.after_gap(next);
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
            if self.segments[i].max_ts < timestamp || self.segments[i].next_seq <= self.first_seq {
                continue;
            }
            self.load_index(i)?;
            let segment = &self.segments[i];
            let entries = &segment
                .index
                .as_ref()
                .expect("index was just loaded")
                .entries;
            // One by one, as the clock may have gone back in between. The file may
            // have more entries than the segment, which ends where the next one starts
            let found = (segment.first_seq..segment.next_seq)
                .zip(entries)
                .filter(|(_, e)| e.ts >= timestamp)
                .map(|(seq, _)| seq)
                .find(|seq| *seq >= self.first_seq && !self.deleted.contains(*seq));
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
        while let Some(msg) = self.prev_from(seq)? {
            if msg.subject == subject {
                return Ok(Some(msg));
            }
            seq = msg.seq - 1;
        }
        Ok(None)
    }

    /// Returns the last stored message with a sequence of at most `seq`
    pub fn prev_from(&mut self, seq: u64) -> Result<Option<StoredMessage>, StoreError> {
        let mut seq = seq.min(self.last_seq);
        while seq >= self.first_seq && seq > 0 {
            if self.segment_of(seq).is_none() {
                // Skip to the last message of an earlier segment, if any.
                let i = self.segments.partition_point(|s| s.first_seq <= seq);
                let earlier = self.segments[..i].iter().rev();
                match earlier.into_iter().find(|s| s.next_seq > s.first_seq) {
                    Some(segment) => seq = segment.next_seq - 1,
                    None => break,
                }
                continue;
            }
            if let Some(msg) = self.get(seq)? {
                return Ok(Some(msg));
            }
            seq = self.deleted.run_start(seq).unwrap_or(seq).saturating_sub(1);
        }
        Ok(None)
    }

    /// [`Self::append`] for an owner that keeps [`Stored`]
    pub(crate) fn store(
        &mut self,
        subject: &[u8],
        headers: Option<&[u8]>,
        payload: &[u8],
        timestamp: i64,
    ) -> Result<Stored, StoreError> {
        let seq = self.append(subject, headers, payload, timestamp)?;
        let len = self.last_len;
        Ok(Stored { seq, len })
    }

    /// Finds a message that was read just now
    pub(crate) fn stored(&mut self, seq: u64) -> Result<Stored, StoreError> {
        let len = match self.segment_of(seq) {
            Some(i) => self.entry(i, seq)?.len,
            None => 0,
        };
        Ok(Stored { seq, len })
    }

    /// Removes one message; returns `false` if it was not stored
    pub fn delete(&mut self, seq: u64) -> Result<bool, StoreError> {
        self.delete_message(seq, None)
    }

    /// [`Self::delete`] without reading its segment
    pub(crate) fn delete_stored(&mut self, message: Stored) -> Result<bool, StoreError> {
        self.delete_message(message.seq, Some(message.len))
    }

    fn delete_message(&mut self, seq: u64, len: Option<u32>) -> Result<bool, StoreError> {
        if seq < self.first_seq
            || seq > self.last_seq
            || self.deleted.contains(seq)
            || self.segment_of(seq).is_none()
        {
            return Ok(false);
        }
        self.roll_if_needed(self.last_seq + 1)?;
        self.record_limited()?;
        self.write_delete(seq);
        self.forget(seq, len)?;
        self.after_write()?;
        self.drop_consumed_segments()?;
        if let Some(i) = self.segment_of(seq) {
            self.tidy_segment(i);
        }
        Ok(true)
    }

    /// Writes down which messages the limits removed, as they would come back
    /// if the limits had room for them when the store is opened
    fn record_limited(&mut self) -> Result<(), StoreError> {
        if self.limited.is_empty() {
            return Ok(());
        }
        let limited: Vec<u64> = self.limited.iter_from(0).take(MAX_LIMITED + 1).collect();
        if limited.len() > MAX_LIMITED || self.segments.is_empty() {
            return self.write_head(self.first_seq);
        }
        for seq in limited {
            self.write_delete(seq);
        }
        self.limited.clear();
        Ok(())
    }

    /// Buffers a delete record in the active segment
    fn write_delete(&mut self, seq: u64) {
        let start = self.wbuf.len();
        record::encode(&mut self.wbuf, &Record::Delete { seq });
        let segment = self.segments.last_mut().expect("an active segment");
        segment.len += (self.wbuf.len() - start) as u64;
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
        self.torn = false;
        self.writer = None;
        self.unsynced.clear();
        self.read_cache = None;
        self.last_seq = next_seq - 1;
        self.first_seq = next_seq;
        self.deleted.clear();
        self.skipped.clear();
        self.cached.clear();
        self.msgs = 0;
        self.bytes = 0;
        // A file that cannot be removed holds nothing that is stored any more:
        // it is ignored, and removed the next time the store is opened.
        let retired = self.retired.drain(..).map(|r| r.path);
        for path in self.segments.drain(..).map(|s| s.path).chain(retired) {
            if let Err(e) = remove_file(&path) {
                warn!("{e}");
            }
        }
        sync_dir(&self.dir)?;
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

    fn write_head(&mut self, first_seq: u64) -> Result<(), StoreError> {
        let json = serde_json::to_vec(&Head { first_seq }).expect("Head serializes");
        let path = self.dir.join(HEAD_FILE);
        write_atomically(&path, &json).ctx("write", &path)?;
        self.head = first_seq;
        self.limited.clear();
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
            return self.open_writer();
        }
        self.start_segment(next_seq)
    }

    /// Opens the active segment for appending, if it is not yet
    fn open_writer(&mut self) -> Result<(), StoreError> {
        if let (None, Some(segment)) = (&self.writer, self.segments.last()) {
            let path = &segment.path;
            let file = OpenOptions::new().append(true).open(path);
            self.writer = Some(file.ctx("open", path)?);
        }
        Ok(())
    }

    /// Closes the active segment and starts a new one at `next_seq`
    fn start_segment(&mut self, next_seq: u64) -> Result<(), StoreError> {
        self.flush()?;
        let path = self.dir.join(format!("{next_seq:020}{SEGMENT_SUFFIX}"));
        // A file of that name can only be left over from a failed attempt, as
        // no message had this sequence yet.
        let writer = private(OpenOptions::new().create(true).write(true).truncate(true))
            .open(&path)
            .and_then(|_| OpenOptions::new().append(true).open(&path))
            .ctx("create", &path)?;
        let reader = File::open(&path).ctx("open", &path)?;
        self.dir_dirty = true;
        // The closed segment is synced with the next sync, not now: waiting
        // for the disk here would hold up every publish.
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
        self.writer = Some(writer);
        self.segments.push(Segment {
            first_seq: next_seq,
            next_seq,
            last_ts: 0,
            max_ts: i64::MIN,
            len: 0,
            msgs: 0,
            live: 0,
            compact_at: u64::MAX,
            path,
            index: Some(SegmentIndex {
                file: reader,
                entries: Vec::new(),
            }),
        });
        // Messages of the segment just closed may have been deleted already
        if self.segments.len() > 2 {
            self.tidy_segment(self.segments.len() - 2);
        }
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
                self.first_seq = self.next_segment_start(seq).min(self.last_seq + 1);
                self.trim_deleted();
                continue;
            };
            match self.entry(i, seq) {
                Ok(entry) if entry.ts >= cutoff => break,
                // One that cannot be read any more must not keep those after
                // it for good.
                Ok(_) | Err(StoreError::Corrupt { .. }) => self.remove_first()?,
                Err(e) => return Err(e),
            }
        }
        self.drop_consumed_segments()
    }

    fn first_live_seq(&self) -> u64 {
        let mut seq = self.after_gap(self.first_seq);
        while let Some(end) = self.deleted.run_end(seq) {
            seq = self.after_gap(end + 1);
        }
        seq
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
        let mut missing: Vec<u64> = self.deleted.iter_from(self.first_seq).take(max).collect();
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
        self.first_seq = self.first_live_seq();
        self.trim_deleted();
    }

    /// Forgets the deleted messages that `first_seq` went past
    fn trim_deleted(&mut self) {
        if let Some(before) = self.first_seq.checked_sub(1) {
            self.deleted.remove_range(0, before);
            self.skipped.remove_range(0, before);
        }
    }

    /// Moves the start of the stream past its oldest message
    fn remove_first(&mut self) -> Result<(), StoreError> {
        self.skip_dead_front();
        if self.first_seq > self.last_seq {
            return Ok(());
        }
        let seq = self.first_seq;
        if seq >= self.watch.from {
            self.note_removed(seq)?;
            if self.first_seq != seq {
                // Damaged, and gone already
                return Ok(());
            }
        }
        if let Some(i) = self.segment_of(seq) {
            self.uncount(i, seq, None)?;
            if seq >= self.head {
                self.limited.insert(seq);
            }
        }
        self.first_seq += 1;
        self.skip_dead_front();
        Ok(())
    }

    fn note_removed(&mut self, seq: u64) -> Result<(), StoreError> {
        if self.watch.removed.messages.len() >= MAX_REMOVED {
            self.watch.removed.more = true;
        }
        if self.watch.removed.more {
            return Ok(());
        }
        let subject = if seq >= self.watch.subjects_from {
            // A copy, as the block it was read into is much larger
            let msg = self.get(seq)?;
            msg.map(|m| Bytes::copy_from_slice(&m.subject))
        } else {
            None
        };
        self.watch.removed.messages.push((seq, subject));
        Ok(())
    }

    /// Notes the messages from `from` on that the limits remove, for
    /// [`Self::take_removed`]; those from `subjects_from` on with their
    /// subjects, which takes reading them
    pub fn watch_removals(&mut self, from: u64, subjects_from: u64) {
        self.watch.from = from;
        self.watch.subjects_from = subjects_from;
    }

    /// The messages noted since the last call
    pub fn take_removed(&mut self) -> Removed {
        std::mem::take(&mut self.watch.removed)
    }

    /// Takes a message out of the counts and marks it deleted
    fn forget(&mut self, seq: u64, len: Option<u32>) -> Result<(), StoreError> {
        if seq < self.first_seq || seq > self.last_seq || self.deleted.contains(seq) {
            return Ok(());
        }
        let Some(i) = self.segment_of(seq) else {
            return Ok(());
        };
        self.uncount(i, seq, len)?;
        if seq == self.first_seq {
            self.first_seq += 1;
            self.skip_dead_front();
        } else {
            self.deleted.insert(seq);
        }
        Ok(())
    }

    /// Takes a message of segment `i` out of the counts, whose size is looked up
    /// unless it is given
    fn uncount(&mut self, i: usize, seq: u64, len: Option<u32>) -> Result<(), StoreError> {
        let len = match len.map_or_else(|| self.entry(i, seq).map(|entry| entry.len), Ok) {
            Ok(len) => u64::from(len),
            // It cannot be read any more, but has to be removable
            Err(StoreError::Corrupt { .. }) => 0,
            Err(e) => return Err(e),
        };
        self.msgs = self.msgs.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(len);
        let segment = &mut self.segments[i];
        segment.msgs = segment.msgs.saturating_sub(1);
        segment.live = segment.live.saturating_sub(len);
        if segment.msgs == 0 {
            // A size that was given may be a little off, if the segment was
            // rewritten since
            self.bytes = self.bytes.saturating_sub(segment.live);
            segment.live = 0;
        }
        Ok(())
    }

    /// Removes segment `i` if all its messages are gone, and rewrites it if
    /// few are left; returns whether it removed it. The active segment stays
    /// as it is.
    fn tidy_segment(&mut self, i: usize) -> bool {
        let Some(segment) = self.segments.get(i) else {
            return false;
        };
        if i + 1 >= self.segments.len() {
            return false;
        }
        let from = segment.first_seq.max(self.first_seq);
        let held = segment.next_seq.saturating_sub(from);
        // Not counted in `deleted`, which may have as many ranges as the
        // segment has messages
        let dead = held.saturating_sub(segment.msgs);
        if i > 0 && dead == held {
            if let Err(e) = self.open_writer() {
                debug!("Keeping an empty segment for now: {e}");
                return false;
            }
            self.retire(i);
            return true;
        }
        let (live, len) = (segment.live, segment.len);
        let sparse = live <= segment.compact_at
            && live < len / SPARSE
            && len - live >= COMPACT_MIN
            // The oldest segment is on its way out, unless it is deletes that
            // emptied it.
            && (i > 0 || dead >= (held - dead).saturating_mul(SPARSE - 1).max(1024));
        if !sparse {
            return false;
        }
        // Not again before it has halved, whether or not this one succeeds
        self.segments[i].compact_at = live / 2;
        if let Err(e) = self.rewrite(i) {
            debug!("Failed to compact a segment: {e}");
        }
        false
    }

    /// Takes a segment without messages out of the store. The delete records
    /// in it that are still needed move to the active segment.
    fn retire(&mut self, i: usize) {
        let segment = self.segments.remove(i);
        let last_seq = segment.next_seq - 1;
        self.cached.retain(|s| *s != segment.first_seq);
        self.unsynced.retain(|(path, _)| *path != segment.path);
        self.drop_read_cache(segment.first_seq);
        self.retired.push(Retired {
            first_seq: segment.first_seq,
            last_seq,
            path: segment.path.clone(),
            mark: None,
        });
        if last_seq >= segment.first_seq {
            self.deleted.remove_range(segment.first_seq, last_seq);
            self.skipped.remove_range(segment.first_seq, last_seq);
        }
        match scan_segment(&segment.path, false, false) {
            Ok(scan) => {
                self.cover_front(&scan.tombstones);
                for seq in scan.tombstones {
                    if self.needs_delete_record(seq) {
                        self.write_delete(seq);
                    }
                }
                self.dirty = true;
            }
            Err(e) => warn!("Some deleted messages may come back after a restart: {e}"),
        }
    }

    /// Notes where the messages start if that replaces some of the delete
    /// records, those of messages at the start of the oldest segment
    fn cover_front(&mut self, deletes: &[u64]) {
        if deletes.iter().any(|seq| self.is_consumed(*seq)) {
            if let Err(e) = self.write_head(self.first_seq) {
                debug!("Keeping delete records instead: {e}");
            }
        }
    }

    /// Whether the message is before the start of the stream, but would be
    /// read again from the oldest segment
    fn is_consumed(&self, seq: u64) -> bool {
        let oldest = self.segments.first().map_or(u64::MAX, |s| s.first_seq);
        seq < self.first_seq && seq >= oldest && seq >= self.head
    }

    /// Whether a delete record is all that keeps a message from coming back
    fn needs_delete_record(&self, seq: u64) -> bool {
        let done = self.progress().done_through;
        self.is_consumed(seq)
            || (self.deleted.contains(seq) && !self.skipped.contains(seq))
            || self.retired.iter().any(|r| {
                (r.first_seq..=r.last_seq).contains(&seq) && r.mark.is_none_or(|m| m > done)
            })
    }

    /// Writes a closed segment again without its deleted messages. A crash
    /// leaves the old file or the new one.
    fn rewrite(&mut self, i: usize) -> Result<(), StoreError> {
        let path = self.segments[i].path.clone();
        let data = std::fs::read(&path).ctx("read", &path)?;
        let scan = scan(&data, &path, false, false)?;
        let mut out = Vec::new();
        self.cover_front(&scan.tombstones);
        for seq in scan.tombstones {
            if self.needs_delete_record(seq) {
                record::encode(&mut out, &Record::Delete { seq });
            }
        }
        let segment = &self.segments[i];
        let (mut skip, mut last_ts, mut live) = (0, 0, 0);
        let mut skipped = SeqSet::default();
        for (seq, entry) in (segment.first_seq..segment.next_seq).zip(&scan.entries) {
            let from = entry.offset as usize;
            let record = match record::decode(&data[from..from + entry.len as usize]) {
                Decoded::Record(record @ Record::Message { .. }, _)
                    if seq >= self.first_seq && !self.deleted.contains(seq) =>
                {
                    record
                }
                _ => {
                    skip += 1;
                    skipped.insert(seq);
                    continue;
                }
            };
            if skip > 0 {
                record::encode(&mut out, &Record::Skip { count: skip });
                skip = 0;
            }
            if let Record::Message {
                subject,
                headers,
                payload,
                ..
            } = record
            {
                let ts_delta = entry.ts.wrapping_sub(last_ts);
                last_ts = entry.ts;
                let start = out.len();
                record::encode(
                    &mut out,
                    &Record::Message {
                        ts_delta,
                        subject,
                        headers,
                        payload,
                    },
                );
                live += (out.len() - start) as u64;
            }
        }
        if skip > 0 {
            record::encode(&mut out, &Record::Skip { count: skip });
        }
        write_atomically(&path, &out).ctx("compact", &path)?;
        let first_seq = segment.first_seq;
        self.drop_read_cache(first_seq);
        self.unsynced.retain(|(p, _)| *p != path);
        self.cached.retain(|s| *s != first_seq);
        for seq in skipped.iter_from(self.first_seq) {
            self.skipped.insert(seq);
        }
        // The sizes counted are those of the records in the file
        let segment = &mut self.segments[i];
        self.bytes = (self.bytes + live).saturating_sub(segment.live);
        segment.live = live;
        segment.index = None;
        segment.len = out.len() as u64;
        segment.last_ts = last_ts;
        Ok(())
    }

    fn drop_read_cache(&mut self, first_seq: u64) {
        if self
            .read_cache
            .as_ref()
            .is_some_and(|c| c.first_seq == first_seq)
        {
            self.read_cache = None;
        }
    }

    /// Removes segment files whose messages are all gone, except the active one
    fn drop_consumed_segments(&mut self) -> Result<(), StoreError> {
        // Files waiting to be removed go before the segments after them, which
        // have the delete records of their messages.
        while let Some(k) = self
            .retired
            .iter()
            .position(|r| r.last_seq < self.first_seq)
        {
            remove_file(&self.retired[k].path)?;
            self.retired.remove(k);
            self.dir_dirty = true;
        }
        while self.segments.len() > 1 && self.segments[0].next_seq <= self.first_seq {
            let segment = self.segments.remove(0);
            self.cached.retain(|s| *s != segment.first_seq);
            self.unsynced.retain(|(path, _)| *path != segment.path);
            self.drop_read_cache(segment.first_seq);
            remove_file(&segment.path)?;
            // A removal undone by a power cut is harmless: the limits that
            // removed the segment are applied again on open.
            self.dir_dirty = true;
            self.limited.remove_range(0, segment.next_seq - 1);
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
        let scan = scan_segment(&path, false, false)?;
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
    max_ts: i64,
    len: u64,
}

/// Reads a segment, truncating a torn write at the end of the active segment
///
/// What is damaged elsewhere is left out: a record followed by an intact one
/// takes its sequence without a message, and nothing after any other damage can
/// be used, as the sequences are not known. `report` says so in the log.
fn scan_segment(path: &Utf8Path, is_last: bool, report: bool) -> Result<Scan, StoreError> {
    let data = std::fs::read(path).ctx("read", path)?;
    let scan = scan(&data, path, is_last, report)?;
    if is_last && scan.len < data.len() as u64 {
        truncate(path, scan.len)?;
        let file = OpenOptions::new().write(true).open(path);
        file.and_then(|f| f.sync_all()).ctx("sync", path)?;
    }
    Ok(scan)
}

fn scan(data: &[u8], path: &Utf8Path, is_last: bool, report: bool) -> Result<Scan, StoreError> {
    let mut scan = Scan {
        entries: Vec::new(),
        tombstones: Vec::new(),
        last_ts: 0,
        max_ts: i64::MIN,
        len: 0,
    };
    let mut offset = 0usize;
    let gone = |ts| IndexEntry {
        offset: 0,
        len: 0,
        ts,
    };
    while offset < data.len() {
        match record::decode(&data[offset..]) {
            Decoded::Record(record, len) => {
                match record {
                    Record::Message { ts_delta, .. } => {
                        // As appended: the difference may wrap around.
                        scan.last_ts = scan.last_ts.wrapping_add(ts_delta);
                        scan.max_ts = scan.max_ts.max(scan.last_ts);
                        scan.entries.push(IndexEntry {
                            offset: offset as u32,
                            len: len as u32,
                            ts: scan.last_ts,
                        });
                    }
                    Record::Delete { seq } => scan.tombstones.push(seq),
                    Record::Skip { count } => {
                        if count.saturating_add(scan.entries.len() as u64) > MAX_SEGMENT_SEQS {
                            if report {
                                error!("Ignoring the end of {path}, from offset {offset}: it is damaged");
                            }
                            break;
                        }
                        let ts = scan.last_ts;
                        scan.entries.extend((0..count).map(|_| gone(ts)));
                    }
                }
                offset += len;
            }
            Decoded::Newer => {
                return Err(StoreError::Newer {
                    path: path.to_owned(),
                })
            }
            Decoded::Incomplete | Decoded::Corrupt => {
                let damaged = record::damaged_message(&data[offset..]).filter(|(_, len)| {
                    matches!(
                        record::decode(&data[offset + len..]),
                        Decoded::Record(..) | Decoded::Newer
                    )
                });
                if let Some((ts_delta, len)) = damaged {
                    if report {
                        error!("A stored message is lost: {path} is damaged at offset {offset}");
                    }
                    scan.last_ts = scan.last_ts.wrapping_add(ts_delta.unwrap_or(0));
                    scan.entries.push(gone(scan.last_ts));
                    offset += len;
                    continue;
                }
                let rest = data.len() - offset;
                if !report {
                } else if is_last {
                    // The process or the machine stopped in the middle of a write
                    warn!("Truncating {path} at offset {offset} after an incomplete write ({rest} bytes discarded)");
                } else {
                    error!("Stored messages are lost: {path} is damaged from offset {offset} on ({rest} bytes)");
                }
                break;
            }
        }
    }
    scan.len = offset as u64;
    Ok(scan)
}

fn truncate(path: &Utf8Path, len: u64) -> Result<(), StoreError> {
    OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.set_len(len))
        .ctx("truncate", path)
}

/// Removes a file, unless it is gone already
fn remove_file(path: &Utf8Path) -> Result<(), StoreError> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e).ctx("remove", path),
        _ => Ok(()),
    }
}

/// Where the last purge ended. Without it, or if it is damaged, that is where
/// the segments start
fn read_head(dir: &Utf8Path) -> Result<Option<Head>, StoreError> {
    let path = dir.join(HEAD_FILE);
    match std::fs::read(&path) {
        Ok(data) => Ok(serde_json::from_slice(&data)
            .inspect_err(|e| error!("Ignoring {path}, which is damaged: {e}"))
            .ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) if is_unreadable(&e) => {
            error!("Ignoring {path}, which cannot be read: {e}");
            Ok(None)
        }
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
