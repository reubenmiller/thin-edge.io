//! Exercises the stream store outside of unit tests
//!
//! ```text
//! store_tool write DIR SYNC     append numbered messages forever, printing each acked sequence
//! store_tool check DIR          verify the stored messages, print the last sequence
//! store_tool bench DIR SYNC N SIZE   append N messages of SIZE bytes, then replay them
//! ```
//!
//! SYNC is `always`, `never` or an interval in milliseconds.
//! `write` and `check` back the crash loop: the stored payload of each
//! message names its own sequence, so `check` can tell lost or reordered
//! messages from ones cut short by a kill.

use anyhow::bail;
use anyhow::Context;
use camino::Utf8PathBuf;
use std::io::Write;
use std::time::Duration;
use std::time::Instant;
use tedge_broker::store::now_nanos;
use tedge_broker::store::StoreConfig;
use tedge_broker::store::StreamStore;
use tedge_broker::store::SyncPolicy;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["write", dir, sync] => write(dir.into(), sync_policy(sync)?),
        ["check", dir] => check(dir.into()),
        ["bench", dir, sync, n, size] => {
            bench(dir.into(), sync_policy(sync)?, n.parse()?, size.parse()?)
        }
        _ => bail!("usage: store_tool write DIR SYNC | check DIR | bench DIR SYNC N SIZE"),
    }
}

fn sync_policy(s: &str) -> anyhow::Result<SyncPolicy> {
    Ok(match s {
        "always" => SyncPolicy::Always,
        "never" => SyncPolicy::Never,
        ms => SyncPolicy::Interval(Duration::from_millis(ms.parse().context("SYNC")?)),
    })
}

fn config(sync: SyncPolicy) -> StoreConfig {
    StoreConfig {
        segment_size: 64 * 1024,
        max_msgs: Some(50_000),
        sync,
        ..StoreConfig::default()
    }
}

fn write(dir: Utf8PathBuf, sync: SyncPolicy) -> anyhow::Result<()> {
    let mut store = StreamStore::open(&dir, config(sync))?;
    let mut out = std::io::stdout().lock();
    loop {
        let seq = store.state().last_seq + 1;
        let payload = format!("message {seq} {}", "x".repeat((seq % 200) as usize));
        let got = store.append(b"crash.test", None, payload.as_bytes(), now_nanos())?;
        assert_eq!(got, seq);
        // Only report a message once it is written: appends are buffered.
        store.flush()?;
        writeln!(out, "{seq}")?;
        out.flush()?;
    }
}

fn check(dir: Utf8PathBuf) -> anyhow::Result<()> {
    let mut store = StreamStore::open(&dir, config(SyncPolicy::Never))?;
    let state = store.state();
    let mut expected = state.first_seq;
    while let Some(msg) = store.next_from(expected)? {
        if msg.seq != expected {
            bail!("gap: expected {expected}, found {}", msg.seq);
        }
        let want = format!(
            "message {} {}",
            msg.seq,
            "x".repeat((msg.seq % 200) as usize)
        );
        if msg.payload != want.as_bytes() {
            bail!("wrong payload at {}", msg.seq);
        }
        expected += 1;
    }
    if expected != state.last_seq + 1 {
        bail!(
            "stream ends at {} but last_seq is {}",
            expected - 1,
            state.last_seq
        );
    }
    println!("{}", state.last_seq);
    Ok(())
}

fn bench(dir: Utf8PathBuf, sync: SyncPolicy, n: u64, size: usize) -> anyhow::Result<()> {
    let mut store = StreamStore::open(
        &dir,
        StoreConfig {
            sync,
            ..StoreConfig::default()
        },
    )?;
    let payload = vec![b'x'; size];
    let start = Instant::now();
    for i in 0..n {
        let subject = format!("fill.dev{}.temp", i % 100);
        store.append(subject.as_bytes(), None, &payload, now_nanos())?;
    }
    store.sync()?;
    let write_secs = start.elapsed().as_secs_f64();

    let start = Instant::now();
    let mut seq = 0;
    let mut read = 0u64;
    while let Some(msg) = store.next_from(seq + 1)? {
        seq = msg.seq;
        read += 1;
    }
    let read_secs = start.elapsed().as_secs_f64();

    let mut disk = 0;
    for entry in dir.read_dir_utf8()? {
        disk += entry?.metadata()?.len();
    }
    println!(
        "{{\"msgs\":{n},\"msg_size\":{size},\"store_bytes\":{disk},\"raw_bytes\":{},\"append_msgs_per_sec\":{:.0},\"replay_msgs_per_sec\":{:.0},\"replayed\":{read}}}",
        n * size as u64,
        n as f64 / write_secs,
        read as f64 / read_secs,
    );
    Ok(())
}
