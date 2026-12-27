//! A log of short-lived records in a directory in RAM
//!
//! A [`StreamStore`](super::StreamStore) spares the flash: it writes little, and
//! moves nothing it does not have to. In RAM writing is cheap, but every record
//! that is added and deleted again takes CPU time, so this log keeps as little
//! account of them as it can.
//!
//! Records are known by an id that the owner chooses. Segment files are numbered
//! and hold the records of [`super::record`], messages with their id in place of
//! the timestamp, and deletes by id. Only the oldest segment is ever removed, once
//! nothing in it is live. All that its delete records are about was in it, or in
//! a segment removed before it, so they are never needed again. If a record that
//! stays keeps the log from shrinking, what is live in the oldest segment is
//! written again at the end.
//!
//! What was flushed survives a crash of the broker. Nothing survives a power cut,
//! so nothing is ever synced.

use super::record;
use super::record::Decoded;
use super::record::Record;
use super::IoContext;
use super::StoreError;
use super::WRITE_BUFFER;
use crate::files::create_private_dir;
use crate::files::private;
use bytes::Bytes;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use tracing::debug;
use tracing::warn;

const SUFFIX: &str = ".log";
/// Small, as the files take memory
const SEGMENT: u64 = 128 * 1024;
/// How much the files may hold beyond twice what is live
const SLACK: u64 = 4 * SEGMENT;

/// Where a record is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct At {
    segment: u64,
    offset: u32,
    len: u32,
}

/// A record read back
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub id: u64,
    pub subject: Bytes,
    pub payload: Bytes,
}

/// What [`RamLog::open`] found
pub(crate) struct Opened {
    pub log: RamLog,
    /// The live records, in no particular order
    pub records: Vec<(At, Entry)>,
    /// An id above all that were used
    pub next_id: u64,
}

/// The segment read last, for reading the records in it one after the other
#[derive(Default)]
pub(crate) struct Cache(Option<(u64, Bytes)>);

pub(crate) struct RamLog {
    dir: Utf8PathBuf,
    /// Oldest first; the last one is written to
    segments: VecDeque<Segment>,
    /// The number of the next segment
    next: u64,
    /// The last segment, if this process started it
    writer: Option<File>,
    /// The end of the last segment, not written yet
    wbuf: Vec<u8>,
    /// A write failed halfway: the next one has to go back to where it started
    torn: bool,
    /// Bytes in all segments, and of the live records
    size: u64,
    live: u64,
    /// The only copies of some records are not written yet
    moved: bool,
}

struct Segment {
    number: u64,
    len: u64,
    /// The records written to it, live or not
    ids: Vec<u64>,
    /// How many of them are live
    live: usize,
}

/// Encodes a record, for [`RamLog::append`]
pub(crate) fn encode(id: u64, subject: &[u8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(subject.len() + payload.len() + 32);
    let message = Record::Message {
        ts_delta: id as i64,
        subject,
        headers: None,
        payload,
    };
    record::encode(&mut out, &message);
    out
}

impl RamLog {
    /// Opens the log in this directory. What is damaged is lost. Fails if a file cannot be read, and changes
    /// nothing then: the next start may be able to.
    pub fn open(dir: &Utf8Path) -> Result<Opened, StoreError> {
        create_private_dir(dir).ctx("create", dir)?;
        let mut numbers = Vec::new();
        for file in dir.read_dir_utf8().ctx("read", dir)? {
            let file = file.ctx("read", dir)?;
            let number = file.file_name().strip_suffix(SUFFIX);
            numbers.extend(number.and_then(|n| n.parse::<u64>().ok()));
        }
        numbers.sort_unstable();
        let mut log = RamLog {
            dir: dir.to_owned(),
            segments: VecDeque::new(),
            next: numbers.last().map_or(1, |n| n.saturating_add(1)),
            writer: None,
            wbuf: Vec::new(),
            torn: false,
            size: 0,
            live: 0,
            moved: false,
        };
        let mut found: HashMap<u64, (At, Entry)> = HashMap::new();
        let mut next_id = 1;
        for number in numbers {
            let path = log.path(number);
            let data = Bytes::from(std::fs::read(&path).ctx("read", &path)?);
            let mut ids = Vec::new();
            let mut offset = 0;
            while offset < data.len() {
                let (record, len) = match record::decode(&data[offset..]) {
                    Decoded::Record(record, len) => (record, len),
                    // Cut short by a crash, most likely
                    _ => {
                        debug!("{path} ends at {offset}, of {} bytes", data.len());
                        break;
                    }
                };
                let id = match record {
                    Record::Message {
                        ts_delta,
                        subject,
                        payload,
                        ..
                    } => {
                        let id = ts_delta as u64;
                        let at = At {
                            segment: number,
                            offset: offset as u32,
                            len: len as u32,
                        };
                        let entry = Entry {
                            id,
                            subject: data.slice_ref(subject),
                            payload: data.slice_ref(payload),
                        };
                        // The later one, if it was moved
                        found.insert(id, (at, entry));
                        ids.push(id);
                        id
                    }
                    Record::Delete { seq: id } => {
                        found.remove(&id);
                        id
                    }
                    Record::Skip { .. } => 0,
                };
                next_id = next_id.max(id.saturating_add(1));
                offset += len;
            }
            log.size += data.len() as u64;
            log.segments.push_back(Segment {
                number,
                len: data.len() as u64,
                ids,
                live: 0,
            });
        }
        for (at, _) in found.values() {
            log.live += u64::from(at.len);
            if let Some(segment) = log.segment(at.segment) {
                segment.live += 1;
            }
        }
        Ok(Opened {
            log,
            records: found.into_values().collect(),
            next_id,
        })
    }

    /// Bytes of the live records
    pub fn live(&self) -> u64 {
        self.live
    }

    /// Adds a record that [`encode`] made. It is in the file after the next
    /// [`Self::flush`]. If this fails, it was not added.
    pub fn append(&mut self, id: u64, encoded: &[u8]) -> Result<At, StoreError> {
        if self.wbuf.len() >= WRITE_BUFFER {
            self.flush()?;
        }
        let full = self.segments.back().is_none_or(|s| s.len >= SEGMENT);
        if full || self.writer.is_none() {
            self.start_segment()?;
        }
        let segment = self.segments.back_mut().expect("one was started");
        let at = At {
            segment: segment.number,
            offset: u32::try_from(segment.len).expect("segments are far smaller than 4 GiB"),
            len: encoded.len() as u32,
        };
        segment.len += encoded.len() as u64;
        segment.ids.push(id);
        segment.live += 1;
        self.size += encoded.len() as u64;
        self.live += encoded.len() as u64;
        self.wbuf.extend_from_slice(encoded);
        Ok(at)
    }

    /// Deletes a record, which is at `at`. If the delete cannot be written later
    /// on, the record is back after a crash.
    pub fn delete(&mut self, id: u64, at: At) {
        self.live = self.live.saturating_sub(u64::from(at.len));
        if let Some(segment) = self.segment(at.segment) {
            segment.live = segment.live.saturating_sub(1);
        }
        if self.writer.is_none() {
            if let Err(e) = self.start_segment() {
                debug!("Failed to delete a record: {e}");
                return;
            }
        }
        let start = self.wbuf.len();
        record::encode(&mut self.wbuf, &Record::Delete { seq: id });
        let len = (self.wbuf.len() - start) as u64;
        self.size += len;
        if let Some(segment) = self.segments.back_mut() {
            segment.len += len;
        }
        self.drop_oldest();
    }

    /// Moves what is live in the oldest segment to the end if the files hold far
    /// more than is live. `place` returns where a record is, if it is still in this
    /// log, after changing that to the place it was moved to, if there is one.
    pub fn compact(
        &mut self,
        mut place: impl FnMut(u64, Option<At>) -> Option<At>,
    ) -> Result<(), StoreError> {
        if self.size <= 2 * self.live + SLACK || self.segments.len() < 2 {
            return Ok(());
        }
        let number = self.segments[0].number;
        let ids = std::mem::take(&mut self.segments[0].ids);
        let mut cache = Cache::default();
        let mut result = Ok(());
        for id in &ids {
            let Some(at) = place(*id, None).filter(|at| at.segment == number) else {
                continue;
            };
            let moved = self
                .bytes(at, &mut cache)
                .and_then(|encoded| self.append(*id, &encoded));
            match moved {
                Ok(to) => {
                    self.live = self.live.saturating_sub(u64::from(at.len));
                    self.segments[0].live = self.segments[0].live.saturating_sub(1);
                    self.moved = true;
                    place(*id, Some(to));
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        self.segments[0].ids = ids;
        result?;
        self.flush()?;
        self.drop_oldest();
        Ok(())
    }

    /// Reads a record
    pub fn read(&mut self, id: u64, at: At, cache: &mut Cache) -> Result<Entry, StoreError> {
        let data = self.bytes(at, cache)?;
        match record::decode(&data) {
            Decoded::Record(
                Record::Message {
                    subject, payload, ..
                },
                _,
            ) => Ok(Entry {
                id,
                subject: data.slice_ref(subject),
                payload: data.slice_ref(payload),
            }),
            _ => Err(self.corrupt(at)),
        }
    }

    /// Hands what was added and deleted to the operating system, so that it
    /// survives the broker. If that fails, it is still in memory.
    pub fn flush(&mut self) -> Result<(), StoreError> {
        let (Some(segment), Some(writer)) = (self.segments.back(), self.writer.as_mut()) else {
            return Ok(());
        };
        if self.wbuf.is_empty() {
            return Ok(());
        }
        let written = segment.len - self.wbuf.len() as u64;
        let number = segment.number;
        let mut write = || {
            if self.torn {
                writer.seek(SeekFrom::Start(written))?;
            }
            writer.write_all(&self.wbuf)
        };
        let result = write();
        self.torn = result.is_err();
        if result.is_err() {
            return result.ctx("write", &self.path(number));
        }
        self.wbuf.clear();
        if self.wbuf.capacity() > 4 * WRITE_BUFFER {
            self.wbuf = Vec::new();
        }
        self.moved = false;
        Ok(())
    }

    /// Removes the log, and what is in it
    pub fn discard(mut self) {
        self.wbuf.clear();
        if let Err(e) = std::fs::remove_dir_all(&self.dir) {
            warn!("Failed to remove {}: {e}", self.dir);
        }
    }

    fn path(&self, number: u64) -> Utf8PathBuf {
        self.dir.join(format!("{number:020}{SUFFIX}"))
    }

    fn segment(&mut self, number: u64) -> Option<&mut Segment> {
        let i = self.segments.binary_search_by_key(&number, |s| s.number);
        self.segments.get_mut(i.ok()?)
    }

    fn corrupt(&self, at: At) -> StoreError {
        StoreError::Corrupt {
            path: self.path(at.segment),
            offset: u64::from(at.offset),
        }
    }

    /// The encoded record at `at`
    fn bytes(&mut self, at: At, cache: &mut Cache) -> Result<Bytes, StoreError> {
        let (start, end) = (at.offset as usize, at.offset as usize + at.len as usize);
        let cached = |cache: &Cache| {
            let (number, data) = cache.0.as_ref()?;
            (*number == at.segment && end <= data.len()).then(|| data.slice(start..end))
        };
        if let Some(record) = cached(cache) {
            return Ok(record);
        }
        if self.segments.back().is_some_and(|s| s.number == at.segment) {
            self.flush()?;
        }
        let path = self.path(at.segment);
        let data = std::fs::read(&path).ctx("read", &path)?;
        cache.0 = Some((at.segment, Bytes::from(data)));
        cached(cache).ok_or_else(|| self.corrupt(at))
    }

    fn start_segment(&mut self) -> Result<(), StoreError> {
        self.flush()?;
        let path = self.path(self.next);
        let file = private(OpenOptions::new().create(true).write(true).truncate(true)).open(&path);
        self.writer = Some(file.ctx("create", &path)?);
        self.segments.push_back(Segment {
            number: self.next,
            len: 0,
            ids: Vec::new(),
            live: 0,
        });
        self.next += 1;
        Ok(())
    }

    /// Removes the oldest segments without live records
    fn drop_oldest(&mut self) {
        while self.segments.len() > 1 && self.segments[0].live == 0 && !self.moved {
            let path = self.path(self.segments[0].number);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    debug!("Failed to remove {path}: {e}");
                    return;
                }
                _ => self.size -= self.segments[0].len,
            }
            self.segments.pop_front();
        }
    }
}

impl Drop for RamLog {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            debug!("{e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;
    use std::collections::BTreeMap;

    fn temp() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap().join("ram");
        (dir, path)
    }

    fn open(dir: &Utf8Path) -> (RamLog, Vec<(At, Entry)>, u64) {
        let opened = RamLog::open(dir).unwrap();
        (opened.log, opened.records, opened.next_id)
    }

    fn found(dir: &Utf8Path) -> BTreeMap<u64, Vec<u8>> {
        let (_, found, _) = open(dir);
        let found = found.into_iter();
        found.map(|(_, e)| (e.id, e.payload.to_vec())).collect()
    }

    fn files(dir: &Utf8Path) -> usize {
        dir.read_dir_utf8().unwrap().count()
    }

    #[test]
    fn what_was_flushed_and_not_deleted_is_read_back() {
        let (_guard, dir) = temp();
        let (mut log, before, next) = open(&dir);
        assert_eq!((before.len(), next), (0, 1));
        let at: Vec<At> = (1..=3)
            .map(|id| log.append(id, &encode(id, b"s", &[id as u8])).unwrap())
            .collect();
        log.delete(2, at[1]);
        log.flush().unwrap();
        // Not dropped, as in a crash
        std::mem::forget(log);
        let (mut log, before, next) = open(&dir);
        assert_eq!((before.len(), next), (2, 4));
        let mut cache = Cache::default();
        for (at, entry) in &before {
            assert_eq!(&log.read(entry.id, *at, &mut cache).unwrap(), entry);
            log.delete(entry.id, *at);
        }
        drop(log);
        assert_eq!(found(&dir), BTreeMap::new());
    }

    #[test]
    fn a_write_cut_short_loses_only_what_is_after_it() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        for id in 1..=2 {
            log.append(id, &encode(id, b"s", b"payload")).unwrap();
        }
        drop(log);
        let file = dir.join("00000000000000000001.log");
        let data = std::fs::read(&file).unwrap();
        std::fs::write(&file, &data[..data.len() - 1]).unwrap();
        let (mut log, before, _) = open(&dir);
        assert_eq!(before.len(), 1);
        // What is added goes to another file, not after the damage
        log.append(3, &encode(3, b"s", b"new")).unwrap();
        drop(log);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn a_failed_write_is_done_again_from_its_start() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        log.append(1, &encode(1, b"s", b"one")).unwrap();
        log.flush().unwrap();
        log.append(2, &encode(2, b"s", b"two")).unwrap();
        // Half of it was written when the tmpfs was full
        let half = log.wbuf[..log.wbuf.len() / 2].to_vec();
        log.writer.as_mut().unwrap().write_all(&half).unwrap();
        log.torn = true;
        log.append(3, &encode(3, b"s", b"three")).unwrap();
        log.flush().unwrap();
        std::mem::forget(log);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [1, 2, 3]);
    }

    /// Adds and deletes at random, with a crash now and then, and compares the
    /// log with a map. Whatever stays, the files hold little more than is live.
    #[test]
    fn holds_what_a_map_would() {
        for seed in 0..20 {
            let mut rng = fastrand::Rng::with_seed(seed);
            let (_guard, dir) = temp();
            let (mut log, ..) = open(&dir);
            let mut places: HashMap<u64, At> = HashMap::new();
            let mut model: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
            let keep = rng.usize(1..400);
            for id in 1..=4_000 {
                let payload = vec![id as u8; rng.usize(0..1500)];
                let at = log.append(id, &encode(id, b"s", &payload)).unwrap();
                places.insert(id, at);
                model.insert(id, payload);
                log.compact(|id, to| {
                    let at = places.get_mut(&id)?;
                    *at = to.unwrap_or(*at);
                    Some(*at)
                })
                .unwrap();
                while model.len() > keep {
                    // Mostly the oldest, as subscribers acknowledge in order
                    let nth = match rng.u8(..) {
                        0..200 => 0,
                        _ => rng.usize(..model.len()),
                    };
                    let id = *model.keys().nth(nth).unwrap();
                    model.remove(&id);
                    log.delete(id, places.remove(&id).unwrap());
                }
                assert!(log.size <= 2 * log.live + SLACK + 2 * SEGMENT);
                if rng.u16(..) < 60 {
                    log.flush().unwrap();
                    std::mem::forget(log);
                    let (again, before, next) = open(&dir);
                    assert_eq!(next, id + 1);
                    assert_eq!(
                        again.live,
                        before.iter().map(|b| u64::from(b.0.len)).sum::<u64>()
                    );
                    places = before.iter().map(|(at, e)| (e.id, *at)).collect();
                    let before: BTreeMap<_, _> = before
                        .into_iter()
                        .map(|(_, e)| (e.id, e.payload.to_vec()))
                        .collect();
                    assert_eq!(before, model);
                    log = again;
                }
            }
            for (id, at) in places.drain() {
                log.delete(id, at);
            }
            assert_eq!((log.live, files(&dir)), (0, 1));
        }
    }

    #[test]
    fn a_moved_record_is_not_lost_while_its_copy_is_not_written() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        let first = log.append(1, &encode(1, b"s", b"kept")).unwrap();
        let big = vec![0; SEGMENT as usize];
        let second = log.append(2, &encode(2, b"s", &big)).unwrap();
        log.flush().unwrap();
        // As compact() does, up to the write that then fails
        let mut cache = Cache::default();
        let copy = log.bytes(first, &mut cache).unwrap();
        log.append(1, &copy).unwrap();
        log.segments[0].live -= 1;
        log.moved = true;
        log.delete(2, second);
        assert_eq!(files(&dir), 2);
        log.flush().unwrap();
        log.delete(3, second);
        assert_eq!(files(&dir), 1);
        std::mem::forget(log);
        assert_eq!(found(&dir)[&1], b"kept");
    }
}
