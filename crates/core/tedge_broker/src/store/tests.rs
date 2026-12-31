use super::*;
use pretty_assertions::assert_eq;
use std::io::Seek;
use std::io::SeekFrom;

struct TestStore {
    _dir: tempfile::TempDir,
    path: Utf8PathBuf,
}

impl TestStore {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap().join("stream");
        TestStore { _dir: dir, path }
    }

    fn open(&self, config: StoreConfig) -> StreamStore {
        StreamStore::open(&self.path, config).unwrap()
    }

    fn segment_files(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .path
            .read_dir_utf8()
            .unwrap()
            .map(|e| e.unwrap().file_name().to_owned())
            .filter(|n| n.ends_with(SEGMENT_SUFFIX))
            .collect();
        names.sort();
        names
    }
}

fn small_segments() -> StoreConfig {
    StoreConfig {
        segment_size: 256,
        sync: SyncPolicy::Never,
        ..StoreConfig::default()
    }
}

fn append(store: &mut StreamStore, subject: &str, payload: &str) -> u64 {
    store
        .append(subject.as_bytes(), None, payload.as_bytes(), now_nanos())
        .unwrap()
}

fn payloads(store: &mut StreamStore) -> Vec<String> {
    let mut out = Vec::new();
    let mut seq = 0;
    while let Some(msg) = store.next_from(seq + 1).unwrap() {
        seq = msg.seq;
        out.push(String::from_utf8(msg.payload.to_vec()).unwrap());
    }
    out
}

#[test]
fn messages_get_consecutive_sequences_and_read_back() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    assert_eq!(append(&mut store, "a", "one"), 1);
    assert_eq!(append(&mut store, "b", "two"), 2);
    store
        .append(
            b"c",
            Some(b"NATS/1.0\r\nK: v\r\n\r\n"),
            b"three",
            i64::MAX - 42,
        )
        .unwrap();

    let msg = store.get(3).unwrap().unwrap();
    assert_eq!(msg.subject, &b"c"[..]);
    assert_eq!(
        msg.headers.as_deref(),
        Some(&b"NATS/1.0\r\nK: v\r\n\r\n"[..])
    );
    assert_eq!(msg.timestamp, i64::MAX - 42);
    assert_eq!(payloads(&mut store), vec!["one", "two", "three"]);
    assert_eq!(store.get(4).unwrap(), None);
}

#[test]
fn messages_survive_reopening_across_many_segments() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..100 {
        append(&mut store, "s", &format!("message {i}"));
    }
    let before = store.state();
    drop(store);
    assert!(t.segment_files().len() > 5);

    let mut store = t.open(small_segments());
    assert_eq!(store.state(), before);
    let all = payloads(&mut store);
    assert_eq!(all.len(), 100);
    assert_eq!(all[57], "message 57");
    assert_eq!(append(&mut store, "s", "next"), 101);
}

#[test]
fn a_torn_write_is_truncated_and_later_messages_still_append() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "kept");
    append(&mut store, "s", "torn");
    drop(store);

    // Cut the last record in half, as a crash in the middle of write() would.
    let last = t.path.join(t.segment_files().pop().unwrap());
    let len = std::fs::metadata(&last).unwrap().len();
    let file = OpenOptions::new().write(true).open(&last).unwrap();
    file.set_len(len - 5).unwrap();

    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.state().last_seq, 1);
    assert_eq!(append(&mut store, "s", "after"), 2);
    drop(store);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["kept", "after"]);
}

#[test]
fn garbage_after_the_last_record_is_discarded() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "kept");
    drop(store);

    let last = t.path.join(t.segment_files().pop().unwrap());
    let mut file = OpenOptions::new().write(true).open(&last).unwrap();
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(&[0xff; 37]).unwrap();

    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["kept"]);
}

#[test]
fn a_damaged_message_in_an_older_segment_is_the_only_one_lost() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..40 {
        append(&mut store, "s", &format!("message {i}"));
    }
    drop(store);

    let first = t.path.join(&t.segment_files()[0]);
    let mut data = std::fs::read(&first).unwrap();
    let at = data.windows(9).position(|w| w == b"message 2").unwrap();
    data[at] ^= 0x40;
    std::fs::write(&first, data).unwrap();

    let mut store = t.open(small_segments());
    let mut expected: Vec<String> = (0..40).map(|i| format!("message {i}")).collect();
    expected.remove(2);
    assert_eq!(payloads(&mut store), expected);
    assert_eq!(store.state().msgs, 39);
    assert_eq!(store.get(3).unwrap(), None);
    assert_eq!(store.get(4).unwrap().unwrap().payload, "message 3");
    assert_eq!(append(&mut store, "s", "next"), 41);
}

#[test]
fn an_older_segment_cut_short_loses_only_its_end() {
    // The power fails after a segment was closed but before it was synced
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 1..=80 {
        append(&mut store, "s", &format!("message {i}"));
    }
    drop(store);
    let files = t.segment_files();
    let cut = t.path.join(&files[1]);
    truncate(&cut, std::fs::metadata(&cut).unwrap().len() / 2).unwrap();

    for _ in 0..2 {
        let mut store = t.open(small_segments());
        let left = payloads(&mut store);
        assert!((60..80).contains(&left.len()), "{}", left.len());
        assert_eq!(left.first().unwrap(), "message 1");
        assert_eq!(left.last().unwrap(), "message 80");
        assert_eq!(store.state().last_seq, 80);
        assert_eq!(store.state().msgs, left.len() as u64);
    }
}

#[test]
fn a_damaged_message_in_the_active_segment_keeps_those_after_it() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    for i in 0..10 {
        append(&mut store, "s", &format!("message {i}"));
    }
    drop(store);
    let path = t.path.join(&t.segment_files()[0]);
    let mut data = std::fs::read(&path).unwrap();
    let at = data.windows(9).position(|w| w == b"message 4").unwrap();
    data[at] ^= 1;
    std::fs::write(&path, data).unwrap();
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.state().msgs, 9);
    assert_eq!(append(&mut store, "s", "new"), 11);
    drop(store);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.get(10).unwrap().unwrap().payload, "message 9");
    assert_eq!(store.get(11).unwrap().unwrap().payload, "new");
}

#[test]
fn files_of_a_later_version_are_left_alone() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "a");
    drop(store);
    let path = t.path.join(&t.segment_files()[0]);
    let mut data = std::fs::read(&path).unwrap();
    let body = [9, 1];
    data.push(body.len() as u8 + 4);
    data.extend_from_slice(&body);
    data.extend_from_slice(&record::crc32(&body).to_le_bytes());
    std::fs::write(&path, &data).unwrap();
    assert!(matches!(
        StreamStore::open(&t.path, StoreConfig::default()),
        Err(StoreError::Newer { .. })
    ));
    assert_eq!(std::fs::read(&path).unwrap(), data);
}

#[test]
fn a_damaged_head_file_does_not_make_the_messages_unusable() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "a");
    drop(store);
    std::fs::write(t.path.join(HEAD_FILE), "{\"first").unwrap();
    assert_eq!(payloads(&mut t.open(StoreConfig::default())), vec!["a"]);
}

/// A stand-in for a full disk: the active segment opened read-only refuses
/// every write, and `written` puts a part of the data in it, as a write that
/// runs out of space does
fn fail_writes(store: &mut StreamStore, written: usize) {
    let path = store.segments.last().unwrap().path.clone();
    let part = store.wbuf[..written].to_vec();
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&part).unwrap();
    store.writer = Some(File::open(&path).unwrap());
}

fn space_returns(store: &mut StreamStore) {
    let path = &store.segments.last().unwrap().path;
    store.writer = Some(OpenOptions::new().append(true).open(path).unwrap());
}

/// For the tests of what uses a store
impl StreamStore {
    pub(crate) fn fail_writes(&mut self) {
        fail_writes(self, 0);
    }

    pub(crate) fn space_returns(&mut self) {
        space_returns(self);
    }
}

#[test]
fn a_failed_write_leaves_no_trace_in_the_file() {
    let t = TestStore::new();
    let config = StoreConfig {
        sync: SyncPolicy::Never,
        ..StoreConfig::default()
    };
    let mut store = t.open(config.clone());
    for i in 1..=10 {
        append(&mut store, "s", &format!("message {i}"));
    }
    store.flush().unwrap();
    for round in 0..3 {
        for i in 0..10 {
            append(&mut store, "s", &format!("message {}", 11 + 10 * round + i));
        }
        fail_writes(&mut store, 25);
        assert!(store.flush().is_err());
        assert!(store.is_dirty());
        space_returns(&mut store);
        // Not yet written, and still readable
        let last = store.state().last_seq;
        assert_eq!(
            store.get(last).unwrap().unwrap().payload,
            format!("message {last}")
        );
    }
    store.sync().unwrap();
    let expected: Vec<String> = (1..=40).map(|i| format!("message {i}")).collect();
    assert_eq!(payloads(&mut store), expected);
    std::mem::forget(store); // A crash
    assert_eq!(payloads(&mut t.open(config)), expected);
}

#[test]
fn appends_are_refused_while_the_buffer_cannot_be_written() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig {
        sync: SyncPolicy::Never,
        ..StoreConfig::default()
    });
    append(&mut store, "s", "first");
    store.flush().unwrap();
    fail_writes(&mut store, 0);
    let payload = [0u8; 1000];
    let mut appended = 1;
    let mut refused = 0;
    for _ in 0..500 {
        match store.append(b"s", None, &payload, 1) {
            Ok(_) => appended += 1,
            Err(_) => refused += 1,
        }
    }
    assert!(refused > 400, "{refused}");
    // What was refused was not stored
    assert_eq!(store.state().msgs, appended);
    assert!(store.wbuf.len() < 2 * WRITE_BUFFER);
    space_returns(&mut store);
    append(&mut store, "s", "again");
    assert_eq!(store.state().msgs, appended + 1);
}

// Directories are not synced on Windows, so that cannot fail there
#[cfg(unix)]
#[test]
fn a_failed_sync_is_tried_again_with_the_next() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    append(&mut store, "s", "a");
    let mark = store.sync_mark();
    let mut work = store.take_sync_work().unwrap().unwrap();
    // A directory that is gone cannot be synced
    work.dir = Some(t.path.join("gone"));
    assert!(work.run().is_err());
    assert!(!store.is_synced(mark));
    assert!(store.is_dirty());
    // Put right, as nothing else can be done about it here
    store.progress().failed[0].dir = Some(t.path.clone());
    let work = store.take_sync_work().unwrap().expect("another try");
    assert_eq!(work.files.len(), 1);
    work.run().unwrap();
    assert!(store.is_synced(mark));
    assert!(!store.is_dirty());
}

#[test]
fn a_left_over_segment_file_does_not_stop_the_store() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    append(&mut store, "s", "a");
    // As if the file had been created but could not be opened a second time
    std::fs::write(t.path.join(format!("{:020}{SEGMENT_SUFFIX}", 100)), "x").unwrap();
    store.skip_to(100).unwrap();
    assert_eq!(append(&mut store, "s", "b"), 100);
    drop(store);
    assert_eq!(payloads(&mut t.open(small_segments())), vec!["a", "b"]);
}

fn never_sync() -> StoreConfig {
    StoreConfig {
        sync: SyncPolicy::Never,
        segment_size: 64 * 1024,
        ..StoreConfig::default()
    }
}

#[test]
fn one_old_message_does_not_keep_the_segments_after_it() {
    let t = TestStore::new();
    let mut store = t.open(never_sync());
    append(&mut store, "config", "kept");
    let mut last = 0;
    for i in 0..20_000 {
        let seq = append(&mut store, "status", &format!("{i:0200}"));
        if last > 0 {
            store.delete(last).unwrap();
        }
        last = seq;
        if i % 1000 == 0 {
            store.sync().unwrap();
        }
    }
    store.sync().unwrap();
    assert_eq!(store.state().msgs, 2);
    assert!(store.file_bytes() < 300_000, "{}", store.file_bytes());
    let files = t.segment_files().len();
    assert!(files <= 4, "{files}");
    assert!(store.deleted.ranges() <= 4);
    assert_eq!(store.num_deleted(), last - 2);
    assert_eq!(store.count_from(1), 2);
    let state = store.state();
    drop(store);
    let mut store = t.open(never_sync());
    assert_eq!(store.state(), state);
    assert_eq!(store.get(1).unwrap().unwrap().payload, "kept");
    assert_eq!(store.next_from(2).unwrap().unwrap().seq, last);
}

/// Deletes, limits, purges, restarts and crashes at random: what is stored
/// stays the same as in a plain map, and the files in proportion to it
#[test]
fn compaction_never_changes_what_is_stored() {
    // More of them with STORE_TEST_SEEDS=from..to
    let seeds = std::env::var("STORE_TEST_SEEDS").unwrap_or("0..5".into());
    let (from, to) = seeds.split_once("..").unwrap();
    for seed in from.parse().unwrap()..to.parse().unwrap() {
        let mut rng = fastrand::Rng::with_seed(seed);
        let t = TestStore::new();
        let config = StoreConfig {
            segment_size: 32 * 1024,
            ..never_sync()
        };
        let mut store = t.open(config.clone());
        let mut model: std::collections::BTreeMap<u64, String> = Default::default();
        // Some rounds keep few keys, others many
        let keep = rng.usize(1..400);
        for step in 0..5_000 {
            let payload = format!("{step:0>width$}", width = rng.usize(5..200));
            let seq = append(&mut store, "s", &payload);
            model.insert(seq, payload);
            while model.len() > keep {
                // Mostly a recent one, so that old ones stay scattered
                let recent = model.len() - 1 - rng.usize(0..model.len().min(20));
                let k = if rng.u8(0..50) == 0 { 0 } else { recent };
                let seq = *model.keys().nth(k).unwrap();
                model.remove(&seq);
                assert!(store.delete(seq).unwrap());
            }
            match rng.u32(0..1_600) {
                0 => {
                    let to = *model.keys().nth(model.len() / 3).unwrap();
                    store.purge_before(to).unwrap();
                    model.retain(|s, _| *s >= to);
                }
                1..=4 => {
                    store.flush().unwrap();
                    std::mem::forget(store); // The process is killed
                    store = t.open(config.clone());
                }
                5..=8 => {
                    drop(store);
                    store = t.open(config.clone());
                }
                9..=30 => store.sync().unwrap(),
                _ => {}
            }
            if step % 997 == 0 || step == 4_999 {
                let mut seq = 0;
                let mut left = Vec::new();
                while let Some(m) = store.next_from(seq + 1).unwrap() {
                    seq = m.seq;
                    left.push((seq, String::from_utf8(m.payload.to_vec()).unwrap()));
                }
                let expected: Vec<_> = model.iter().map(|(s, p)| (*s, p.clone())).collect();
                let only = |a: &[(u64, String)], b: &[(u64, String)]| -> Vec<u64> {
                    a.iter().filter(|m| !b.contains(m)).map(|m| m.0).collect()
                };
                assert!(
                    left == expected,
                    "seed {seed}, step {step}: extra {:?}, missing {:?}",
                    only(&left, &expected),
                    only(&expected, &left)
                );
                assert_eq!(store.state().msgs, model.len() as u64, "seed {seed}");
                let from = rng.u64(1..=seq);
                assert_eq!(store.count_from(from), model.range(from..).count() as u64);
                let live: u64 = store.segments.iter().map(|s| s.live).sum();
                assert_eq!(live, store.state().bytes, "seed {seed}, step {step}");
            }
        }
        store.sync().unwrap();
        let (files, live) = (store.file_bytes(), store.state().bytes);
        // Per segment: a quarter live, or less than 8 KiB to free
        let bound = 5 * live + store.segments.len() as u64 * 12_000 + 5 * 32 * 1024;
        assert!(files < bound, "seed {seed}: {files} bytes for {live}");
        store.sync().unwrap();
        assert_eq!(t.segment_files().len(), store.segments.len(), "seed {seed}");
    }
}

#[cfg(unix)]
#[test]
fn stored_messages_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let t = TestStore::new();
    let mode = |path: &Utf8Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    // A directory of an earlier version
    std::fs::create_dir_all(&t.path).unwrap();
    std::fs::set_permissions(&t.path, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut store = t.open(small_segments());
    append(&mut store, "s", "a");
    store.purge().unwrap();
    append(&mut store, "s", "b");
    assert_eq!(mode(&t.path), 0o700);
    assert_eq!(mode(&t.path.join(&t.segment_files()[0])), 0o600);
    assert_eq!(mode(&t.path.join(HEAD_FILE)), 0o600);
}

#[test]
fn max_msgs_removes_the_oldest_and_whole_segment_files() {
    let t = TestStore::new();
    let config = StoreConfig {
        max_msgs: Some(10),
        ..small_segments()
    };
    let mut store = t.open(config.clone());
    for i in 0..100 {
        append(&mut store, "s", &format!("message {i}"));
    }
    let state = store.state();
    assert_eq!(state.msgs, 10);
    assert_eq!(state.first_seq, 91);
    assert!(t.segment_files().len() <= 3, "{:?}", t.segment_files());
    drop(store);

    let mut store = t.open(config);
    assert_eq!(store.state(), state);
    assert_eq!(payloads(&mut store)[0], "message 90");
}

#[test]
fn max_bytes_keeps_the_stream_under_the_limit() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig {
        max_bytes: Some(1000),
        ..small_segments()
    });
    for i in 0..200 {
        append(&mut store, "s", &format!("message {i}"));
        assert!(store.state().bytes <= 1000);
    }
    assert_eq!(store.state().last_seq, 200);
}

#[test]
fn max_age_removes_old_messages_on_expire_and_on_open() {
    let t = TestStore::new();
    let config = StoreConfig {
        max_age: Some(Duration::from_secs(60)),
        ..StoreConfig::default()
    };
    let mut store = t.open(config.clone());
    let now = now_nanos();
    let minute = 60_000_000_000;
    store.append(b"s", None, b"old", now - 2 * minute).unwrap();
    store.append(b"s", None, b"new", now).unwrap();
    drop(store);

    let mut store = t.open(config);
    assert_eq!(payloads(&mut store), vec!["new"]);
    store.expire(now + 2 * minute).unwrap();
    assert_eq!(store.state().msgs, 0);
    assert_eq!(store.state().first_seq, 3);
}

#[test]
fn deleted_messages_stay_deleted_after_reopening() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    for p in ["a", "b", "c"] {
        append(&mut store, "s", p);
    }
    assert!(store.delete(2).unwrap());
    assert!(!store.delete(2).unwrap());
    drop(store);

    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["a", "c"]);
    assert_eq!(store.state().msgs, 2);
    assert!(store.delete(1).unwrap());
    assert_eq!(store.state().first_seq, 3);
}

#[test]
fn purge_empties_the_stream_and_sequences_continue() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..30 {
        append(&mut store, "s", &format!("message {i}"));
    }
    assert_eq!(store.purge().unwrap(), 30);
    assert!(t.segment_files().is_empty());
    drop(store);

    let mut store = t.open(small_segments());
    assert_eq!(store.state().msgs, 0);
    assert_eq!(store.state().first_seq, 31);
    assert_eq!(append(&mut store, "s", "after purge"), 31);
    drop(store);
    let mut store = t.open(small_segments());
    assert_eq!(payloads(&mut store), vec!["after purge"]);
}

#[test]
fn finds_messages_by_time_and_last_by_subject() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..50i64 {
        let subject = if i % 2 == 0 { "even" } else { "odd" };
        store
            .append(
                subject.as_bytes(),
                None,
                format!("{i}").as_bytes(),
                1_000 + i * 10,
            )
            .unwrap();
    }
    assert_eq!(store.seq_at_time(1_255).unwrap(), Some(27));
    assert_eq!(store.seq_at_time(0).unwrap(), Some(1));
    assert_eq!(store.seq_at_time(5_000).unwrap(), None);

    let last_even = store.last_for_subject(b"even").unwrap().unwrap();
    assert_eq!(last_even.payload, &b"48"[..]);
    assert_eq!(store.last_for_subject(b"none").unwrap(), None);
}

#[test]
fn reading_old_segments_keeps_only_a_few_indexes_in_memory() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..300 {
        append(&mut store, "s", &format!("message {i}"));
    }
    assert_eq!(payloads(&mut store).len(), 300);
    let loaded = store.segments.iter().filter(|s| s.index.is_some()).count();
    assert!(
        loaded <= StoreConfig::default().cached_segments + 1,
        "{loaded} indexes loaded"
    );
}

#[test]
fn every_sync_policy_stores_the_same_messages() {
    for sync in [
        SyncPolicy::Always,
        SyncPolicy::Interval(Duration::from_millis(1)),
        SyncPolicy::Never,
    ] {
        let t = TestStore::new();
        let config = StoreConfig {
            sync,
            ..small_segments()
        };
        let mut store = t.open(config.clone());
        for i in 0..20 {
            append(&mut store, "s", &format!("{i}"));
        }
        store.sync().unwrap();
        drop(store);
        assert_eq!(payloads(&mut t.open(config)).len(), 20, "{sync:?}");
    }
}

#[test]
fn appended_messages_can_be_read_before_they_are_written() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "buffered");
    let file = t.path.join(t.segment_files().pop().unwrap());
    assert_eq!(std::fs::metadata(&file).unwrap().len(), 0);
    assert_eq!(payloads(&mut store), vec!["buffered"]);

    store.flush().unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() > 0);
}

#[test]
fn sync_work_covers_segments_closed_since_the_last_sync() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    // Record sizes vary with the time between appends; 80 messages fill
    // at least 5 segments of 256 bytes.
    for i in 0..80 {
        append(&mut store, "s", &format!("message {i}"));
    }
    let segments = t.segment_files().len();
    assert!(segments > 3, "{segments} segments");
    let work = store.take_sync_work().unwrap().unwrap();
    // Every closed segment plus the active one, and the directory.
    assert_eq!(work.files.len(), segments);
    assert!(work.dir.is_some());
    work.run().unwrap();
    assert!(!store.is_dirty());
    assert!(store.take_sync_work().unwrap().is_none());
}

/// Writes segment files as a damaged or tampered store directory may have them
fn write_segment(t: &TestStore, first_seq: &str, payloads: &[&str]) {
    std::fs::create_dir_all(&t.path).unwrap();
    let mut data = Vec::new();
    for p in payloads {
        record::encode(
            &mut data,
            &Record::Message {
                ts_delta: 1,
                subject: b"s",
                headers: None,
                payload: p.as_bytes(),
            },
        );
    }
    std::fs::write(t.path.join(format!("{first_seq}{SEGMENT_SUFFIX}")), data).unwrap();
}

#[test]
fn a_segment_numbered_zero_is_ignored() {
    // Found by fuzzing: an empty segment 0 made the last sequence underflow.
    let t = TestStore::new();
    write_segment(&t, "00000000000000000000", &[]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.state().last_seq, 0);
    assert_eq!(append(&mut store, "s", "a"), 1);

    let t = TestStore::new();
    write_segment(&t, "00000000000000000000", &["x"]);
    write_segment(&t, "00000000000000000001", &["a", "b"]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["a", "b"]);
}

#[test]
fn overlapping_segments_do_not_reuse_sequences() {
    let t = TestStore::new();
    write_segment(&t, "00000000000000000001", &["a", "b", "c"]);
    write_segment(&t, "00000000000000000002", &["x"]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["a", "x"]);
    assert_eq!(store.state().msgs, 2);
}

#[test]
fn a_segment_whose_sequences_run_out_is_ignored() {
    let t = TestStore::new();
    write_segment(&t, &u64::MAX.to_string(), &["a", "b"]);
    let store = t.open(StoreConfig::default());
    assert_eq!(store.state().msgs, 0);
}

#[test]
fn a_search_by_time_ends_where_the_segment_does() {
    // Found by fuzzing: the sequences overflowed.
    let t = TestStore::new();
    write_segment(&t, &u64::MAX.to_string(), &["a", "b"]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.seq_at_time(0).unwrap(), None);

    // Only c, whose sequence is taken by the next segment, is that new
    let t = TestStore::new();
    write_segment(&t, "00000000000000000001", &["a", "b", "c"]);
    write_segment(&t, "00000000000000000002", &["x"]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.seq_at_time(1).unwrap(), Some(1));
    assert_eq!(store.seq_at_time(3).unwrap(), None);
}

#[test]
fn gaps_between_segments_are_skipped_rather_than_walked() {
    // Found by fuzzing: reading walked one sequence at a time across the gap.
    let t = TestStore::new();
    write_segment(&t, "00000000000000000001", &["a"]);
    write_segment(&t, "01000000000000000000", &["b"]);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(payloads(&mut store), vec!["a", "b"]);
    assert_eq!(store.last_for_subject(b"other").unwrap(), None);
    assert_eq!(
        store.last_for_subject(b"s").unwrap().unwrap().seq,
        1_000_000_000_000_000_000
    );
    store.delete(1_000_000_000_000_000_000).unwrap();
    assert_eq!(store.last_for_subject(b"s").unwrap().unwrap().seq, 1);
}

#[test]
fn a_purge_far_ahead_of_the_segments_is_applied_at_once() {
    let t = TestStore::new();
    write_segment(&t, "00000000000000000001", &["a", "b"]);
    std::fs::write(
        t.path.join(HEAD_FILE),
        format!("{{\"first_seq\":{}}}", u64::MAX),
    )
    .unwrap();
    let store = t.open(StoreConfig::default());
    assert_eq!(store.state().msgs, 0);
    assert_eq!(store.state().first_seq, u64::MAX);
}

#[test]
fn timestamps_far_apart_are_stored_without_overflow() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    store.append(b"s", None, b"a", i64::MIN).unwrap();
    store.append(b"s", None, b"b", i64::MAX).unwrap();
    drop(store);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.get(1).unwrap().unwrap().timestamp, i64::MIN);
    assert_eq!(store.get(2).unwrap().unwrap().timestamp, i64::MAX);
}

#[test]
fn limits_skip_gaps_between_segments() {
    let t = TestStore::new();
    write_segment(&t, "00000000000000000001", &["a"]);
    write_segment(&t, "01000000000000000000", &["b", "c"]);
    // The purge ends in the gap, with messages after it.
    std::fs::write(t.path.join(HEAD_FILE), "{\"first_seq\":5}").unwrap();
    let config = StoreConfig {
        max_msgs: Some(1),
        max_age: Some(std::time::Duration::from_secs(1)),
        ..StoreConfig::default()
    };
    let mut store = t.open(config);
    assert_eq!(store.state().msgs, 0);
    assert_eq!(payloads(&mut store), Vec::<String>::new());
}

fn write_segment_at(t: &TestStore, first_seq: &str, payloads: &[&str], ts: i64) {
    std::fs::create_dir_all(&t.path).unwrap();
    let mut data = Vec::new();
    for (i, p) in payloads.iter().enumerate() {
        record::encode(
            &mut data,
            &Record::Message {
                ts_delta: if i == 0 { ts } else { 0 },
                subject: b"s",
                headers: None,
                payload: p.as_bytes(),
            },
        );
    }
    std::fs::write(t.path.join(format!("{first_seq}{SEGMENT_SUFFIX}")), data).unwrap();
}

#[test]
fn age_limits_keep_unexpired_messages_after_a_gap() {
    let t = TestStore::new();
    let now = now_nanos();
    write_segment_at(&t, "00000000000000000001", &["a"], now);
    write_segment_at(&t, "00000000000000000005", &["b", "c"], now);
    // The purge ends in the gap, with fresh messages after it.
    std::fs::write(t.path.join(HEAD_FILE), "{\"first_seq\":3}").unwrap();
    let config = StoreConfig {
        max_age: Some(std::time::Duration::from_secs(3600)),
        ..StoreConfig::default()
    };
    let mut store = t.open(config);
    assert_eq!(store.state().msgs, 2);
    assert_eq!(payloads(&mut store), vec!["b", "c"]);
    store.expire(now).unwrap();
    assert_eq!(store.state().msgs, 2);
    assert_eq!(store.state().first_seq, 5);
    assert_eq!(payloads(&mut store), vec!["b", "c"]);
    // Once old enough they go
    store.expire(now + 3_601_000_000_000).unwrap();
    assert_eq!(store.state().msgs, 0);
}

#[test]
fn age_limits_keep_unexpired_messages_after_a_deleted_gap() {
    let t = TestStore::new();
    let now = now_nanos();
    write_segment_at(&t, "00000000000000000001", &["a", "x"], now);
    write_segment_at(&t, "00000000000000000005", &["b"], now);
    let config = StoreConfig {
        max_age: Some(std::time::Duration::from_secs(3600)),
        ..StoreConfig::default()
    };
    let mut store = t.open(config);
    store.delete(2).unwrap();
    store.delete(1).unwrap();
    store.expire(now).unwrap();
    assert_eq!(store.state().msgs, 1);
    assert_eq!(payloads(&mut store), vec!["b"]);
}

#[test]
fn appends_fail_once_sequence_numbers_run_out() {
    let t = TestStore::new();
    std::fs::create_dir_all(&t.path).unwrap();
    std::fs::write(
        t.path.join(HEAD_FILE),
        format!("{{\"first_seq\":{}}}", u64::MAX),
    )
    .unwrap();
    let mut store = t.open(StoreConfig::default());
    assert!(matches!(
        store.append(b"s", None, b"a", 1),
        Err(StoreError::SequencesExhausted { .. })
    ));
}

#[test]
fn purge_before_removes_older_messages_and_survives_reopening() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 1..=20 {
        append(&mut store, "s", &format!("m{i}"));
    }
    store.delete(3).unwrap();
    assert_eq!(store.purge_before(10).unwrap(), 8);
    assert_eq!(store.state().first_seq, 10);
    assert_eq!(store.state().msgs, 11);
    assert_eq!(store.purge_before(5).unwrap(), 0);
    drop(store);
    let mut store = t.open(small_segments());
    assert_eq!(store.state().first_seq, 10);
    assert_eq!(
        payloads(&mut store).first().map(String::as_str),
        Some("m10")
    );
    assert_eq!(store.purge_before(100).unwrap(), 11);
    assert_eq!(store.state().first_seq, 21);
}

#[test]
fn purge_to_continues_numbering_further_on() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    append(&mut store, "s", "a");
    store.purge_to(50).unwrap();
    assert_eq!(append(&mut store, "s", "b"), 50);
    drop(store);
    let mut store = t.open(small_segments());
    assert_eq!(store.state().first_seq, 50);
    assert_eq!(append(&mut store, "s", "c"), 51);
}

#[test]
fn skipped_sequences_are_a_gap_that_reads_and_limits_step_over() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    append(&mut store, "a", "1");
    append(&mut store, "b", "2");
    store.skip_to(1_000_000).unwrap();
    assert_eq!(append(&mut store, "a", "3"), 1_000_000);
    assert_eq!(store.state().msgs, 3);
    assert_eq!(store.num_deleted(), 1_000_000 - 3);
    assert!(store.contains(2) && !store.contains(3) && store.contains(1_000_000));
    assert_eq!(store.next_from(3).unwrap().unwrap().seq, 1_000_000);
    assert_eq!(store.last_for_subject(b"b").unwrap().unwrap().seq, 2);
    assert!(!store.delete(500).unwrap());
    drop(store);

    let mut store = t.open(small_segments());
    assert_eq!(payloads(&mut store), vec!["1", "2", "3"]);
    assert_eq!(append(&mut store, "a", "4"), 1_000_001);
    // Removing the oldest steps over the gap.
    store
        .reconfigure(StoreConfig {
            max_msgs: Some(2),
            ..small_segments()
        })
        .unwrap();
    assert_eq!(store.state().first_seq, 1_000_000);
    assert_eq!(payloads(&mut store), vec!["3", "4"]);
}

#[test]
fn a_skipped_message_takes_a_sequence_and_stores_nothing() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    assert_eq!(store.skip_msg(now_nanos()).unwrap(), 1);
    assert_eq!(append(&mut store, "s", "x"), 2);
    assert_eq!(store.state().msgs, 1);
    assert_eq!(store.state().first_seq, 2);
    drop(store);
    let store = t.open(small_segments());
    assert_eq!(store.state().first_seq, 2);
    assert_eq!(store.state().last_seq, 2);
}

#[test]
fn count_from_counts_stored_messages_across_gaps_and_deletes() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..20 {
        append(&mut store, "s", &format!("message {i:02}"));
    }
    store.delete(5).unwrap();
    store.delete(12).unwrap();
    store.skip_to(31).unwrap();
    for i in 0..3 {
        append(&mut store, "s", &format!("late {i}"));
    }
    store.purge_before(3).unwrap();
    let counted = |store: &mut StreamStore, from: u64| {
        let mut n = 0;
        let mut seq = from;
        while let Some(m) = store.next_from(seq).unwrap() {
            n += 1;
            seq = m.seq + 1;
        }
        n
    };
    for from in [0, 1, 3, 4, 5, 6, 12, 13, 20, 21, 25, 31, 33, 34, 99] {
        assert_eq!(
            store.count_from(from),
            counted(&mut store, from),
            "from {from}"
        );
    }
}

#[test]
fn sync_marks_are_reached_only_when_every_earlier_sync_is_done() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    let clean = store.sync_mark();
    assert!(store.is_synced(clean));

    append(&mut store, "s", "1");
    let first = store.sync_mark();
    assert!(!store.is_synced(first));
    let work1 = store.take_sync_work().unwrap().expect("something to sync");
    assert_eq!(store.sync_mark(), first);

    append(&mut store, "s", "2");
    let second = store.sync_mark();
    let work2 = store.take_sync_work().unwrap().expect("something to sync");

    // The later sync finishing first does not cover the earlier writes.
    work2.run().unwrap();
    assert!(!store.is_synced(first));
    assert!(!store.is_synced(second));
    work1.run().unwrap();
    assert!(store.is_synced(first));
    assert!(store.is_synced(second));

    // Nothing written since: nothing to wait for.
    assert!(store.take_sync_work().unwrap().is_none());
    assert!(store.is_synced(store.sync_mark()));
}

#[test]
fn a_segment_knows_how_many_of_its_messages_are_left() {
    let t = TestStore::new();
    let mut rng = fastrand::Rng::with_seed(11);
    let mut store = t.open(small_segments());
    for round in 0..600 {
        let last = store.state().last_seq;
        match rng.u8(0..10) {
            0..=5 => {
                append(&mut store, "s", "some payload");
            }
            6..=8 => {
                store.delete(rng.u64(0..=last)).unwrap();
            }
            _ if rng.u8(0..8) == 0 => {
                store.purge_before(rng.u64(0..=last)).unwrap();
            }
            _ => {}
        }
        if round % 100 == 99 {
            drop(store);
            store = t.open(small_segments());
        }
        for segment in &store.segments {
            let left = (segment.first_seq..segment.next_seq).filter(|s| store.contains(*s));
            assert_eq!(segment.msgs, left.count() as u64, "round {round}");
        }
    }
}

#[test]
fn a_message_damaged_while_running_is_lost_alone() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    for i in 1..=3 {
        append(&mut store, "s", &format!("message {i}"));
    }
    store.sync().unwrap();
    let path = t.path.join(&t.segment_files()[0]);
    let mut data = std::fs::read(&path).unwrap();
    let at = data.windows(9).position(|w| w == b"message 2").unwrap();
    data[at] ^= 0xff;
    std::fs::write(&path, data).unwrap();

    assert_eq!(payloads(&mut store), ["message 1", "message 3"]);
    assert_eq!(store.state().msgs, 2);
    assert_eq!(store.get(2).unwrap(), None);
    drop(store);
    assert_eq!(
        payloads(&mut t.open(StoreConfig::default())),
        ["message 1", "message 3"]
    );
}

#[test]
fn reads_backwards_over_deleted_and_unused_sequences() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 1..=20 {
        append(&mut store, "s", &i.to_string());
    }
    // As far as a mirror may have to skip
    store.skip_to(1 << 50).unwrap();
    append(&mut store, "s", "far");
    for seq in 5..=20 {
        store.delete(seq).unwrap();
    }
    let far = 1 << 50;
    assert_eq!(store.prev_from(u64::MAX).unwrap().unwrap().seq, far);
    assert_eq!(store.prev_from(far - 1).unwrap().unwrap().seq, 4);
    assert_eq!(store.prev_from(1).unwrap().unwrap().seq, 1);
    assert_eq!(store.prev_from(0).unwrap(), None);
}

#[test]
fn tells_which_watched_messages_the_limits_removed() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig {
        max_msgs: Some(2),
        ..StoreConfig::default()
    });
    store.watch_removals(2, 3);
    for i in 1..=6 {
        append(&mut store, &format!("s.{i}"), "x");
    }
    let removed = store.take_removed();
    assert!(!removed.more);
    assert_eq!(
        removed.messages,
        [
            (2, None),
            (3, Some(Bytes::from("s.3"))),
            (4, Some(Bytes::from("s.4")))
        ]
    );
    assert!(store.take_removed().messages.is_empty());
}

#[test]
fn a_late_sync_leaves_the_files_of_the_next_store_alone() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 1..=30 {
        append(&mut store, "s", &i.to_string());
    }
    store.sync().unwrap();
    // A segment in the middle has no messages any more; its file goes with
    // the next sync, which is still to run when the stream is deleted
    let segment = store.segments[1].first_seq..store.segments[1].next_seq;
    let path = store.segments[1].path.clone();
    for seq in segment {
        store.delete(seq).unwrap();
    }
    let work = store.take_sync_work().unwrap().unwrap();
    drop(store);
    std::fs::write(&path, "of another store").unwrap();
    work.run().unwrap();
    assert!(path.exists());
}

#[test]
fn what_the_limits_removed_does_not_come_back_once_others_are_deleted() {
    for removed in [2, 2 * MAX_LIMITED] {
        for raise in [false, true] {
            let t = TestStore::new();
            let mut config = StoreConfig {
                max_msgs: Some(5),
                sync: SyncPolicy::Never,
                ..StoreConfig::default()
            };
            let mut store = t.open(config.clone());
            for i in 1..=removed + 5 {
                append(&mut store, "s", &i.to_string());
            }
            if raise {
                config.max_msgs = Some(100_000);
                store.reconfigure(config.clone()).unwrap();
            }
            let last = store.state().last_seq;
            for seq in [last, last - 2] {
                assert!(store.delete(seq).unwrap());
            }
            store.flush().unwrap();
            let left = payloads(&mut store);
            assert_eq!(left.len(), 3);
            std::mem::forget(store); // A crash
            let mut store = t.open(config);
            assert_eq!(payloads(&mut store), left, "{removed} {raise}");
            assert_eq!(store.state().first_seq, removed as u64 + 1);
        }
    }
}

#[test]
#[cfg_attr(windows, ignore = "a directory cannot stand in for a damaged file")]
fn a_segment_that_cannot_be_read_costs_only_its_messages() {
    for damaged in ["first", "middle", "last"] {
        let t = TestStore::new();
        let mut store = t.open(small_segments());
        for i in 1..=60 {
            append(&mut store, "s", &format!("message {i}"));
        }
        drop(store);
        let files = t.segment_files();
        let n = match damaged {
            "first" => 0,
            "middle" => 1,
            _ => files.len() - 1,
        };
        let start = |n: usize| {
            files
                .get(n)
                .map_or(61, |f: &String| f[..20].parse().unwrap())
        };
        // Reading a directory fails, as reading a bad block of the flash does
        let bad = t.path.join(&files[n]);
        std::fs::remove_file(&bad).unwrap();
        std::fs::create_dir(&bad).unwrap();
        std::fs::write(bad.join("content"), "x").unwrap();

        let mut left: Vec<String> = (1..=60)
            .filter(|i| !(start(n)..start(n + 1)).contains(i))
            .map(|i| format!("message {i}"))
            .collect();
        for round in 0..2 {
            let mut store = t.open(small_segments());
            assert_eq!(payloads(&mut store), left, "{damaged}");
            assert_eq!(store.state().msgs, left.len() as u64);
            append(&mut store, "s", &format!("new {round}"));
            left.push(format!("new {round}"));
            // Goes through all segments
            for seq in 1..=30 {
                store.delete(seq).unwrap();
            }
            left = payloads(&mut store);
            store.sync().unwrap();
        }
        // Kept, for whoever wants to try to read it
        let kept = t.path.join(format!("{}.damaged", files[n]));
        assert!(kept.join("content").exists());
    }
}

/// Whose name leads to itself: reading it fails, but not because the disk does.
/// A stand-in for a broker that has too many open files
#[cfg(unix)]
fn replace_with_loop(path: &Utf8Path) {
    std::fs::remove_file(path).unwrap();
    std::os::unix::fs::symlink(path, path).unwrap();
}

#[test]
#[cfg(unix)]
fn a_segment_that_cannot_be_read_for_now_stays() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 1..=60 {
        append(&mut store, "s", &format!("message {i}"));
    }
    drop(store);
    let files = t.segment_files();
    let first = t.path.join(&files[0]);
    let content = std::fs::read(&first).unwrap();
    replace_with_loop(&first);
    assert!(StreamStore::open(&t.path, small_segments()).is_err());
    assert_eq!(t.segment_files(), files);

    std::fs::remove_file(&first).unwrap();
    std::fs::write(&first, content).unwrap();
    assert_eq!(t.open(small_segments()).state().msgs, 60);
}

#[test]
#[cfg(unix)]
fn a_purge_that_cannot_be_read_for_now_is_not_undone() {
    let t = TestStore::new();
    let mut store = t.open(StoreConfig::default());
    append(&mut store, "s", "a");
    store.purge().unwrap();
    drop(store);
    replace_with_loop(&t.path.join(HEAD_FILE));
    assert!(StreamStore::open(&t.path, StoreConfig::default()).is_err());
}

#[test]
#[cfg_attr(windows, ignore = "a directory cannot stand in for a damaged file")]
fn a_head_file_that_cannot_be_read_does_not_make_the_messages_unusable() {
    let t = TestStore::new();
    append(&mut t.open(StoreConfig::default()), "s", "a");
    std::fs::create_dir(t.path.join(HEAD_FILE)).unwrap();
    assert_eq!(payloads(&mut t.open(StoreConfig::default())), vec!["a"]);
}

const SECOND: i64 = 1_000_000_000;

#[test]
fn messages_from_before_the_clock_is_set_are_as_old_as_the_ones_before_them() {
    let now = now_nanos();
    let t = TestStore::new();
    // Over several segments
    let config = StoreConfig {
        max_age: Some(Duration::from_secs(7 * 86400)),
        ..small_segments()
    };
    let mut store = t.open(config.clone());
    let add = |store: &mut StreamStore, ts| store.append(b"s", None, b"x", ts).unwrap();
    // Before the reboot, half an hour ago
    for i in 0..10 {
        add(&mut store, now - 1800 * SECOND + i * SECOND);
    }
    // After it, until the time is set
    for i in 0..10 {
        add(&mut store, 60 * SECOND + i * SECOND);
    }
    assert_eq!(store.seq_at_time(now - 3600 * SECOND).unwrap(), Some(1));
    for i in 0..5 {
        add(&mut store, now + i);
    }
    drop(store);
    let mut store = t.open(config);
    store.expire(now).unwrap();
    assert_eq!(store.state().msgs, 25);
    assert_eq!(store.seq_at_time(now - 3600 * SECOND).unwrap(), Some(1));
    assert_eq!(store.seq_at_time(now).unwrap(), Some(21));
}

#[test]
fn finds_messages_by_time_after_the_clock_went_back() {
    // As at a boot with the time of the last shutdown, or a clock that is corrected
    let start = now_nanos();
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..100 {
        let ts = start + i * SECOND - if i < 50 { 0 } else { 70 * SECOND };
        store.append(b"s", None, b"x", ts).unwrap();
    }
    for _ in 0..2 {
        // 21 is the first one 20 seconds after the start, though later ones are older
        for after in [0, 20, 49] {
            let found = store.seq_at_time(start + after * SECOND).unwrap();
            assert_eq!(found, Some(after as u64 + 1));
        }
        drop(store);
        store = t.open(small_segments());
    }
}

#[test]
fn a_message_of_known_size_is_deleted_without_reading_its_segment() {
    let t = TestStore::new();
    let mut store = t.open(never_sync());
    let mut messages = Vec::new();
    for i in 0..2_000_i64 {
        // Far apart now and then, for sizes that change when a segment is
        // rewritten
        let time = now_nanos() + i * i * 1_000_000;
        messages.push(store.store(b"t", None, &[b'x'; 500], time).unwrap());
    }
    assert!(store.segments.len() > 10);
    let state = store.state();
    assert_eq!(
        messages.iter().map(|m| u64::from(m.len)).sum::<u64>(),
        state.bytes
    );
    // Each in another segment than the one before
    let (mut order, mut kept) = (Vec::new(), Vec::new());
    for start in 0..150 {
        for (i, m) in messages.iter().enumerate().skip(start).step_by(150) {
            match i % 100 {
                0 => kept.push(*m),
                _ => order.push(*m),
            }
        }
    }
    for m in &order {
        assert!(store.delete_stored(*m).unwrap());
        assert!(!store.delete_stored(*m).unwrap());
    }
    assert_eq!(store.cached.len(), 0);
    assert_eq!(store.state().msgs, kept.len() as u64);
    // Those that stay can be read, also after a restart
    kept.sort_by_key(|m| m.seq);
    let seqs: Vec<u64> = kept.iter().map(|m| m.seq).collect();
    assert_eq!(live(&mut store), seqs);
    store.sync().unwrap();
    drop(store);
    let mut store = t.open(never_sync());
    assert_eq!(live(&mut store), seqs);
    // and leave nothing behind in the end
    for m in kept {
        let found = store.stored(m.seq).unwrap();
        assert!(store.delete_stored(found).unwrap());
    }
    assert_eq!((store.state().msgs, store.state().bytes), (0, 0));
}

/// The sequences of all messages
fn live(store: &mut StreamStore) -> Vec<u64> {
    let mut seqs = Vec::new();
    while let Some(m) = store.next_from(seqs.last().map_or(0, |s| s + 1)).unwrap() {
        assert_eq!(m.payload.len(), 500);
        seqs.push(m.seq);
    }
    seqs
}
