//! Drives the JetStream engine directly, without connections or its thread;
//! see [crate::fuzzing]

use super::Engine;
use super::Router;
use crate::config::JetStreamConfig;
use crate::protocol::is_valid_publish_subject;
use crate::protocol::Message;
use bytes::Bytes;
use camino::Utf8Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::RwLock;
use std::time::Duration;

/// The engine of a broker whose JetStream store is a given directory
pub struct JetStreamHarness {
    engine: Engine,
    router: Arc<Recorder>,
}

/// Takes what the engine sends: replies, deliveries and heartbeats
#[derive(Default)]
struct Recorder {
    /// Whether anybody is subscribed to anything
    interest: AtomicBool,
    routed: AtomicU64,
}

impl Router for Recorder {
    fn route(&self, to: &[u8], msg: Message) -> usize {
        assert!(
            is_valid_publish_subject(to),
            "the engine sent a message to the invalid subject {to:?}"
        );
        assert!(
            is_valid_publish_subject(&msg.subject),
            "the engine sent a message on the invalid subject {:?}",
            msg.subject
        );
        self.routed.fetch_add(1, Ordering::Relaxed);
        usize::from(self.interest.load(Ordering::Relaxed))
    }

    fn has_interest(&self, _subject: &[u8]) -> bool {
        self.interest.load(Ordering::Relaxed)
    }
}

impl JetStreamHarness {
    /// Opens the streams found in `dir`, as the broker does on start
    pub fn open(dir: &Utf8Path) -> anyhow::Result<Self> {
        let router = Arc::new(Recorder::default());
        let config = JetStreamConfig {
            store_dir: dir.to_owned(),
            // Synced in the background, so a fuzz run does not wait for the disk
            sync_interval: Some(Duration::from_secs(3600)),
            runtime_dir: None,
        };
        let engine = Engine::open(config, router.clone(), Arc::new(RwLock::default()))?;
        Ok(JetStreamHarness { engine, router })
    }

    /// Whether subscribers seem to be there for deliveries
    pub fn set_interest(&mut self, interest: bool) {
        self.router.interest.store(interest, Ordering::Relaxed);
    }

    /// Hands the engine a message as a connection would: one on an API, ack
    /// or stream subject. Messages a client could not publish are ignored.
    pub fn handle(
        &mut self,
        subject: &[u8],
        reply: Option<&[u8]>,
        headers: Option<&[u8]>,
        payload: &[u8],
    ) {
        if !is_valid_publish_subject(subject) || reply.is_some_and(|r| !is_valid_publish_subject(r))
        {
            return;
        }
        let msg = Message {
            subject: Bytes::copy_from_slice(subject),
            reply: reply.map(Bytes::copy_from_slice),
            headers: headers.map(Bytes::copy_from_slice),
            payload: Bytes::copy_from_slice(payload),
        };
        let claimed = msg.subject.starts_with(super::API_PREFIX)
            || msg.subject.starts_with(super::ACK_PREFIX)
            || !self
                .engine
                .subjects
                .read()
                .unwrap()
                .matches(subject)
                .is_empty();
        if claimed {
            self.engine.handle(msg);
        }
    }

    /// Ends a batch: writes appends and sends the publish acks
    pub fn commit(&mut self) {
        self.engine.commit();
    }

    /// Runs the timers: expiry, redelivery, heartbeats, syncs
    pub fn tick(&mut self) {
        self.engine.tick();
    }

    /// Each stream's name and last sequence, which survive a restart
    pub fn streams(&self) -> Vec<(String, u64)> {
        self.engine
            .streams
            .values()
            .map(|s| (s.name.clone(), s.store.state().last_seq))
            .collect()
    }

    /// Saves everything, as on shutdown
    pub fn close(mut self) {
        self.engine.commit();
        for stream in self.engine.streams.values_mut() {
            let _ = stream.flush();
        }
    }
}
