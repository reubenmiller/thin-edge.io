//! Delivery state of a durable consumer
//!
//! A consumer remembers how far it has delivered and which delivered
//! messages are still waiting for an ack. Everything below `ack_floor` is
//! acknowledged. The state is small, so it is saved whole, by writing a
//! temporary file and renaming it over the old one: a crash leaves either
//! the old or the new state, never a mix.
//!
//! Saving after every ack would cost one fsync per message, so the owner
//! saves on a timer. After a crash, messages acked since the last save are
//! delivered again, which at-least-once delivery allows.

use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsumerState {
    /// Stream sequence of the last message handed to the consumer
    pub delivered: u64,
    /// Every stream sequence up to and including this one is acknowledged
    pub ack_floor: u64,
    /// Delivered but not yet acknowledged: stream sequence to delivery count
    pub pending: BTreeMap<u64, u32>,
}

#[derive(Debug, thiserror::Error)]
pub enum ConsumerStateError {
    #[error("Failed to read consumer state {path}: {source}")]
    Read {
        path: Utf8PathBuf,
        source: std::io::Error,
    },

    #[error("Invalid consumer state {path}: {source}")]
    Parse {
        path: Utf8PathBuf,
        source: serde_json::Error,
    },

    #[error("Failed to write consumer state {path}: {source}")]
    Write {
        path: Utf8PathBuf,
        source: std::io::Error,
    },
}

impl ConsumerState {
    /// Loads the saved state, or a fresh one if none was saved yet
    pub fn load(path: &Utf8Path) -> Result<Self, ConsumerStateError> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|source| ConsumerStateError::Parse {
                path: path.to_owned(),
                source,
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ConsumerState::default()),
            Err(source) => Err(ConsumerStateError::Read {
                path: path.to_owned(),
                source,
            }),
        }
    }

    pub fn save(&self, path: &Utf8Path) -> Result<(), ConsumerStateError> {
        let json = serde_json::to_vec(self).expect("ConsumerState serializes");
        crate::files::write_atomically(path, &json).map_err(|source| ConsumerStateError::Write {
            path: path.to_owned(),
            source,
        })
    }

    /// Records that a message was handed to the consumer
    pub fn deliver(&mut self, seq: u64) {
        self.delivered = self.delivered.max(seq);
        *self.pending.entry(seq).or_insert(0) += 1;
    }

    /// Records an ack; returns `false` if the message was not pending
    pub fn ack(&mut self, seq: u64) -> bool {
        if self.pending.remove(&seq).is_none() {
            return false;
        }
        self.ack_floor = match self.pending.keys().next() {
            Some(first_pending) => first_pending.saturating_sub(1),
            None => self.delivered,
        };
        true
    }

    /// Moves the floor past messages the stream no longer holds
    pub fn skip_to(&mut self, first_seq: u64) {
        let floor = first_seq.saturating_sub(1);
        self.pending.retain(|seq, _| *seq > floor);
        self.ack_floor = self.ack_floor.max(floor);
        self.delivered = self.delivered.max(floor);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn ack_floor_stops_at_the_oldest_unacked_message() {
        let mut state = ConsumerState::default();
        for seq in 1..=4 {
            state.deliver(seq);
        }
        assert!(state.ack(1));
        assert!(state.ack(3));
        assert_eq!(state.ack_floor, 1);
        assert!(state.ack(2));
        assert_eq!(state.ack_floor, 3);
        assert!(state.ack(4));
        assert_eq!(state.ack_floor, 4);
        assert!(!state.ack(4));
    }

    #[test]
    fn a_damaged_state_with_sequence_zero_pending_can_be_acked() {
        let mut state: ConsumerState =
            serde_json::from_str(r#"{"delivered":5,"ack_floor":0,"pending":{"0":1,"5":1}}"#)
                .unwrap();
        assert!(state.ack(5));
        assert_eq!(state.ack_floor, 0);
    }

    #[test]
    fn redelivery_counts_attempts() {
        let mut state = ConsumerState::default();
        state.deliver(7);
        state.deliver(7);
        assert_eq!(state.pending.get(&7), Some(&2));
    }

    #[test]
    fn skipping_drops_pending_messages_the_stream_removed() {
        let mut state = ConsumerState::default();
        for seq in 1..=5 {
            state.deliver(seq);
        }
        state.skip_to(4);
        assert_eq!(state.ack_floor, 3);
        assert_eq!(
            state.pending.keys().copied().collect::<Vec<_>>(),
            vec![4, 5]
        );
    }

    #[test]
    fn saved_state_is_loaded_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap().join("c.json");
        assert_eq!(
            ConsumerState::load(&path).unwrap(),
            ConsumerState::default()
        );
        let mut state = ConsumerState::default();
        state.deliver(1);
        state.deliver(2);
        state.ack(1);
        state.save(&path).unwrap();
        assert_eq!(ConsumerState::load(&path).unwrap(), state);
    }
}
