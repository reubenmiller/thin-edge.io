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
        .append(b"c", Some(b"NATS/1.0\r\nK: v\r\n\r\n"), b"three", 42)
        .unwrap();

    let msg = store.get(3).unwrap().unwrap();
    assert_eq!(msg.subject, &b"c"[..]);
    assert_eq!(
        msg.headers.as_deref(),
        Some(&b"NATS/1.0\r\nK: v\r\n\r\n"[..])
    );
    assert_eq!(msg.timestamp, 42);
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
fn corruption_in_an_older_segment_is_reported_not_hidden() {
    let t = TestStore::new();
    let mut store = t.open(small_segments());
    for i in 0..40 {
        append(&mut store, "s", &format!("message {i}"));
    }
    drop(store);

    let first = t.path.join(&t.segment_files()[0]);
    let mut data = std::fs::read(&first).unwrap();
    data[10] ^= 0x40;
    std::fs::write(&first, data).unwrap();

    assert!(matches!(
        StreamStore::open(&t.path, small_segments()),
        Err(StoreError::Corrupt { .. })
    ));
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
    assert_eq!(payloads(&mut store), vec!["a", "b", "c"]);
    assert_eq!(store.state().msgs, 3);
}

#[test]
fn a_segment_whose_sequences_run_out_is_ignored() {
    let t = TestStore::new();
    write_segment(&t, &u64::MAX.to_string(), &["a", "b"]);
    let store = t.open(StoreConfig::default());
    assert_eq!(store.state().msgs, 0);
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
    store.append(b"s", None, b"a", i64::MAX).unwrap();
    store.append(b"s", None, b"b", i64::MIN).unwrap();
    drop(store);
    let mut store = t.open(StoreConfig::default());
    assert_eq!(store.get(1).unwrap().unwrap().timestamp, i64::MAX);
    assert_eq!(store.get(2).unwrap().unwrap().timestamp, i64::MIN);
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
