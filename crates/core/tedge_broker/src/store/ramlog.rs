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
use crate::files::is_unreadable;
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
use tracing::error;
use tracing::warn;

const SUFFIX: &str = ".log";
/// Small, as the files take memory
const SEGMENT: u64 = 128 * 1024;
/// How much the files may hold beyond twice what is live
const SLACK: u64 = 4 * SEGMENT;

/// Files with a higher number are not from this log, which would have to run
/// for ages to get there
const MAX_NUMBER: u64 = 1 << 62;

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
    /// The last segment, which this process started
    writer: File,
    /// The end of the last segment, not written yet
    wbuf: Vec<u8>,
    /// A write failed halfway: the next one has to go back to where it started
    torn: bool,
    /// Bytes in all segments, and of the live records
    size: u64,
    live: u64,
}

struct Segment {
    number: u64,
    len: u64,
    /// The records written to it, live or not
    ids: Vec<u64>,
    /// How many of them are live
    live: usize,
}

fn file_name(number: u64) -> String {
    format!("{number:020}{SUFFIX}")
}

fn create_segment(dir: &Utf8Path, number: u64) -> Result<(File, Segment), StoreError> {
    let path = dir.join(file_name(number));
    let file = private(OpenOptions::new().create(true).write(true).truncate(true)).open(&path);
    let segment = Segment {
        number,
        len: 0,
        ids: Vec::new(),
        live: 0,
    };
    Ok((file.ctx("create", &path)?, segment))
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
    /// Opens the log in this directory. What is damaged is lost. Fails if a file
    /// cannot be read, and changes nothing then: the next start may be able to.
    pub fn open(dir: &Utf8Path) -> Result<Opened, StoreError> {
        create_private_dir(dir).ctx("create", dir)?;
        let mut numbers = Vec::new();
        for file in dir.read_dir_utf8().ctx("read", dir)? {
            let file = file.ctx("read", dir)?;
            let number = file.file_name().strip_suffix(SUFFIX);
            let number = number.and_then(|n| n.parse::<u64>().ok());
            // Only names that this log gives to its files
            let ours = |n: &u64| *n < MAX_NUMBER && file.file_name() == file_name(*n);
            numbers.extend(number.filter(ours));
        }
        numbers.sort_unstable();
        let number = numbers.last().map_or(1, |n| n + 1);
        let mut segments = VecDeque::with_capacity(numbers.len() + 1);
        let mut found: HashMap<u64, (At, Entry)> = HashMap::new();
        let mut next_id = 1;
        let mut intact = 0;
        for number in numbers {
            let path = dir.join(file_name(number));
            let data = match std::fs::read(&path) {
                Err(e) if is_unreadable(&e) => {
                    error!("Stored messages are lost: {path} cannot be read ({e})");
                    let _ = std::fs::remove_file(&path);
                    continue;
                }
                data => Bytes::from(data.ctx("read", &path)?),
            };
            let mut ids = Vec::new();
            let mut offset = 0;
            while offset < data.len() {
                let (record, len) = match record::decode(&data[offset..]) {
                    Decoded::Record(record, len) => (record, len),
                    _ => {
                        let next = record::damaged_len(&data[offset..])
                            .map(|len| offset + len)
                            .filter(|n| matches!(record::decode(&data[*n..]), Decoded::Record(..)));
                        match next {
                            Some(next) => {
                                error!("A stored message is lost: {path} is damaged at offset {offset}");
                                offset = next;
                                continue;
                            }
                            // Cut short by a crash, most likely
                            None => {
                                let rest = data.len() - offset;
                                warn!(
                                    "Ignoring the last {rest} bytes of {path}: an incomplete write"
                                );
                                break;
                            }
                        }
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
            segments.push_back(Segment {
                number,
                len: data.len() as u64,
                ids,
                live: 0,
            });
            intact = offset as u64;
        }
        // Now, so that deletes can always be written
        let (writer, reused) = match (create_segment(dir, number), segments.back_mut()) {
            (Ok((writer, segment)), _) => {
                segments.push_back(segment);
                (writer, false)
            }
            // No room for another file: go on in the last one
            (Err(_), Some(last)) => {
                let path = dir.join(file_name(last.number));
                let file = OpenOptions::new().write(true).open(&path);
                let file = file.and_then(|f| f.set_len(intact).map(|()| f));
                last.len = intact;
                (file.ctx("open", &path)?, true)
            }
            (Err(e), None) => return Err(e),
        };
        let mut log = RamLog {
            dir: dir.to_owned(),
            size: segments.iter().map(|s| s.len).sum(),
            segments,
            next: number + 1,
            writer,
            wbuf: Vec::new(),
            // The next write has to find the end first
            torn: reused,
            live: 0,
        };
        for (at, _) in found.values() {
            log.live += u64::from(at.len);
            if let Some(segment) = log.segment(at.segment) {
                segment.live += 1;
            }
        }
        log.drop_oldest();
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
        self.make_room()?;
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
        if let Err(e) = self.make_room() {
            // It is collected all the same
            debug!("Failed to write the log in {}: {e}", self.dir);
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
        let mut lost = 0;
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
                    place(*id, Some(to));
                }
                // Lost, as the owner finds out when it reads it
                Err(StoreError::Corrupt { .. }) => lost += 1,
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
        }
        self.segments[0].ids = ids;
        if result.is_ok() {
            self.segments[0].live = self.segments[0].live.saturating_sub(lost);
        }
        self.drop_oldest();
        result
    }

    /// Reads a record. Fails with [`StoreError::Corrupt`] if it is lost for good.
    pub fn read(&self, id: u64, at: At, cache: &mut Cache) -> Result<Entry, StoreError> {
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
        let Some(segment) = self.segments.back().filter(|_| !self.wbuf.is_empty()) else {
            return Ok(());
        };
        let written = segment.len - self.wbuf.len() as u64;
        let number = segment.number;
        let mut write = || {
            if self.torn {
                self.writer.seek(SeekFrom::Start(written))?;
            }
            self.writer.write_all(&self.wbuf)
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
        Ok(())
    }

    /// Removes the log, and what is in it
    pub fn discard(mut self) {
        self.wbuf.clear();
        // The oldest first: later ones have the deletes of what is in it
        for segment in &self.segments {
            let path = self.path(segment.number);
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    warn!("Failed to remove {path}: {e}");
                    return;
                }
                _ => {}
            }
        }
        let _ = std::fs::remove_dir(&self.dir);
    }

    /// Makes writes fail from now on, as on a full tmpfs
    #[cfg(test)]
    pub fn fail_writes(&mut self) {
        let path = self.path(self.segments.back().unwrap().number);
        self.writer = File::open(path).unwrap();
    }

    fn path(&self, number: u64) -> Utf8PathBuf {
        self.dir.join(file_name(number))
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
    fn bytes(&self, at: At, cache: &mut Cache) -> Result<Bytes, StoreError> {
        let (start, end) = (at.offset as usize, at.offset as usize + at.len as usize);
        let cached = |cache: &Cache| {
            let (number, data) = cache.0.as_ref()?;
            (*number == at.segment && end <= data.len()).then(|| data.slice(start..end))
        };
        if let Some(record) = cached(cache) {
            return Ok(record);
        }
        // What is not written yet may never be, if the tmpfs is full
        if let Some(last) = self.segments.back().filter(|s| s.number == at.segment) {
            let written = last.len as usize - self.wbuf.len();
            if start >= written {
                let record = self.wbuf.get(start - written..end - written);
                let record = record.ok_or_else(|| self.corrupt(at))?;
                return Ok(Bytes::copy_from_slice(record));
            }
        }
        let path = self.path(at.segment);
        let data = match std::fs::read(&path) {
            Err(e) if is_unreadable(&e) || e.kind() == std::io::ErrorKind::NotFound => {
                debug!("Failed to read {path}: {e}");
                return Err(self.corrupt(at));
            }
            data => data.ctx("read", &path)?,
        };
        cache.0 = Some((at.segment, Bytes::from(data)));
        cached(cache).ok_or_else(|| self.corrupt(at))
    }

    /// Writes what was collected if that is enough, and starts another segment if
    /// the last one is full
    fn make_room(&mut self) -> Result<(), StoreError> {
        if self.wbuf.len() >= WRITE_BUFFER {
            self.flush()?;
        }
        if self.segments.back().is_some_and(|s| s.len >= SEGMENT) {
            self.flush()?;
            let (writer, segment) = create_segment(&self.dir, self.next)?;
            self.writer = writer;
            self.segments.push_back(segment);
            self.next += 1;
        }
        Ok(())
    }

    /// Removes the oldest segments without live records, but not before what may
    /// have replaced those is written
    fn drop_oldest(&mut self) {
        while self.segments.len() > 1 && self.segments[0].live == 0 && self.flush().is_ok() {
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
    fn files_with_other_names_are_left_alone() {
        let (_guard, dir) = temp();
        std::fs::create_dir(&dir).unwrap();
        let names = [format!("{}.log", u64::MAX), "7.log".into(), "x.log".into()];
        for name in &names {
            std::fs::write(dir.join(name), encode(9, b"s", b"other")).unwrap();
        }
        let (mut log, before, next) = open(&dir);
        assert_eq!((before.len(), next), (0, 1));
        log.append(1, &encode(1, b"s", b"one")).unwrap();
        drop(log);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [1]);
        assert!(names.iter().all(|name| dir.join(name).exists()));
    }

    #[test]
    fn damage_costs_only_what_is_damaged() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        let mut at = Vec::new();
        for id in 1..=4 {
            at.push(log.append(id, &encode(id, b"s", b"payload")).unwrap());
        }
        log.delete(4, at[3]);
        drop(log);
        // Another file, which cannot be read at all
        #[cfg(unix)]
        std::fs::create_dir(dir.join(file_name(2))).unwrap();
        let file = dir.join(file_name(1));
        let mut data = std::fs::read(&file).unwrap();
        data[(at[1].offset + at[1].len) as usize - 5] ^= 1;
        std::fs::write(&file, data).unwrap();
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    #[cfg(unix)]
    fn goes_on_in_the_last_file_if_there_is_no_room_for_another() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |dir: &Utf8Path, mode| {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        log.append(1, &encode(1, b"s", b"one")).unwrap();
        drop(log);
        // Cut short, too
        let file = OpenOptions::new().append(true).open(dir.join(file_name(1)));
        file.unwrap()
            .write_all(&encode(2, b"s", b"two")[..5])
            .unwrap();
        mode(&dir, 0o500);
        let opened = RamLog::open(&dir);
        mode(&dir, 0o700);
        let mut opened = opened.unwrap();
        assert_eq!(opened.records.len(), 1);
        opened.log.append(3, &encode(3, b"s", b"three")).unwrap();
        drop(opened);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [1, 3]);
    }

    #[test]
    fn discards_what_is_left_of_it() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        for id in 1..=3 {
            log.append(id, &encode(id, b"s", &vec![0; SEGMENT as usize]))
                .unwrap();
        }
        log.flush().unwrap();
        std::fs::remove_file(dir.join(file_name(1))).unwrap();
        log.discard();
        assert!(!dir.exists());
    }

    #[test]
    fn a_file_that_is_gone_is_not_in_the_way() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        let mut places = HashMap::new();
        let payload = vec![0; 1000];
        let mut add = |log: &mut RamLog, id: u64| {
            let at = log.append(id, &encode(id, b"s", &payload)).unwrap();
            if id > 1 {
                log.delete(id, at);
            } else {
                places.insert(id, at);
            }
            log.compact(|id, to| {
                let at = places.get_mut(&id)?;
                *at = to.unwrap_or(*at);
                Some(*at)
            })
            .unwrap();
        };
        (1..200).for_each(|id| add(&mut log, id));
        std::fs::remove_file(dir.join(file_name(1))).unwrap();
        (200..2000).for_each(|id| add(&mut log, id));
        assert!(files(&dir) < 8, "{} files", files(&dir));
        let lost = log.read(1, places[&1], &mut Cache::default());
        assert!(matches!(lost, Err(StoreError::Corrupt { .. })));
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
        log.writer.write_all(&half).unwrap();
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
    fn what_replaces_a_record_is_written_before_that_is_removed() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        let big = vec![0; SEGMENT as usize];
        let old = log.append(1, &encode(1, b"s", &big)).unwrap();
        log.append(2, &encode(2, b"s", b"new")).unwrap();
        log.delete(1, old);
        assert_eq!(files(&dir), 1);
        std::mem::forget(log);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [2]);
        // Not removed if that cannot be written
        let (mut log, ..) = open(&dir);
        let old = log.append(3, &encode(3, b"s", &big)).unwrap();
        log.append(4, &encode(4, b"s", b"new")).unwrap();
        log.fail_writes();
        log.delete(3, old);
        std::mem::forget(log);
        assert_eq!(found(&dir).into_keys().collect::<Vec<_>>(), [2, 3]);
    }

    #[test]
    fn what_cannot_be_written_can_be_read() {
        let (_guard, dir) = temp();
        let (mut log, ..) = open(&dir);
        let one = log.append(1, &encode(1, b"s", b"one")).unwrap();
        log.flush().unwrap();
        log.fail_writes();
        let two = log.append(2, &encode(2, b"s", b"two")).unwrap();
        assert!(log.flush().is_err());
        let mut cache = Cache::default();
        for (id, at, payload) in [(1, one, "one"), (2, two, "two")] {
            assert_eq!(log.read(id, at, &mut cache).unwrap().payload, payload);
        }
    }
}
