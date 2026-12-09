//! Retained messages and persistent sessions, saved to one file
//!
//! Like mosquitto's `persistence` with `autosave_interval`: the whole state
//! is rewritten (to a temporary file, then renamed) when it changed, at most
//! once per interval, and on shutdown. The file ends with a CRC-32 of the
//! rest; a file that fails the check is ignored with a warning.

use bytes::Buf;
use bytes::BufMut;
use bytes::Bytes;
use camino::Utf8Path;
use std::io::Write;

const MAGIC: &[u8] = b"TEDGE-MQTT-1\n";

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Snapshot {
    /// NATS subject, payload, QoS
    pub retained: Vec<(Bytes, Bytes, u8)>,
    pub sessions: Vec<SavedSession>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct SavedSession {
    pub client_id: String,
    /// MQTT topic filter and granted QoS
    pub filters: Vec<(Bytes, u8)>,
    pub queued: Vec<SavedMessage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedMessage {
    pub topic: Bytes,
    pub payload: Bytes,
    pub qos: u8,
    pub retain: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("Corrupt MQTT state file")]
    Corrupt,
}

impl Snapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::from(MAGIC);
        for (subject, payload, qos) in &self.retained {
            out.put_u8(1);
            put_bytes(&mut out, subject);
            put_bytes(&mut out, payload);
            out.put_u8(*qos);
        }
        for session in &self.sessions {
            out.put_u8(2);
            put_bytes(&mut out, session.client_id.as_bytes());
            out.put_u32(session.filters.len() as u32);
            for (filter, qos) in &session.filters {
                put_bytes(&mut out, filter);
                out.put_u8(*qos);
            }
            out.put_u32(session.queued.len() as u32);
            for m in &session.queued {
                put_bytes(&mut out, &m.topic);
                put_bytes(&mut out, &m.payload);
                out.put_u8(m.qos);
                out.put_u8(u8::from(m.retain));
            }
        }
        let crc = crc32fast::hash(&out);
        out.put_u32(crc);
        out
    }

    pub fn decode(data: &[u8]) -> Result<Snapshot, SnapshotError> {
        let body_len = data
            .len()
            .checked_sub(4)
            .filter(|n| *n >= MAGIC.len())
            .ok_or(SnapshotError::Corrupt)?;
        let (body, mut crc) = data.split_at(body_len);
        if !body.starts_with(MAGIC) || crc32fast::hash(body) != crc.get_u32() {
            return Err(SnapshotError::Corrupt);
        }
        let mut buf = Bytes::copy_from_slice(&body[MAGIC.len()..]);
        let mut snapshot = Snapshot::default();
        while buf.has_remaining() {
            match buf.get_u8() {
                1 => {
                    let subject = get_bytes(&mut buf)?;
                    let payload = get_bytes(&mut buf)?;
                    let qos = get_u8(&mut buf)?;
                    snapshot.retained.push((subject, payload, qos));
                }
                2 => {
                    let client_id = String::from_utf8(get_bytes(&mut buf)?.to_vec())
                        .map_err(|_| SnapshotError::Corrupt)?;
                    let mut session = SavedSession {
                        client_id,
                        ..SavedSession::default()
                    };
                    for _ in 0..get_u32(&mut buf)? {
                        let filter = get_bytes(&mut buf)?;
                        session.filters.push((filter, get_u8(&mut buf)?));
                    }
                    for _ in 0..get_u32(&mut buf)? {
                        session.queued.push(SavedMessage {
                            topic: get_bytes(&mut buf)?,
                            payload: get_bytes(&mut buf)?,
                            qos: get_u8(&mut buf)?,
                            retain: get_u8(&mut buf)? == 1,
                        });
                    }
                    snapshot.sessions.push(session);
                }
                _ => return Err(SnapshotError::Corrupt),
            }
        }
        Ok(snapshot)
    }

    /// Writes the snapshot to `path` atomically and syncs it
    pub fn save(&self, path: &Utf8Path) -> Result<(), SnapshotError> {
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(&self.encode())?;
        file.sync_data()?;
        std::fs::rename(&tmp, path)?;
        if let Some(dir) = path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    /// Reads the snapshot at `path`; a missing file is an empty snapshot
    pub fn load(path: &Utf8Path) -> Result<Snapshot, SnapshotError> {
        match std::fs::read(path) {
            Ok(data) => Snapshot::decode(&data),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Snapshot::default()),
            Err(e) => Err(e.into()),
        }
    }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.put_u32(bytes.len() as u32);
    out.put_slice(bytes);
}

fn get_u8(buf: &mut Bytes) -> Result<u8, SnapshotError> {
    if !buf.has_remaining() {
        return Err(SnapshotError::Corrupt);
    }
    Ok(buf.get_u8())
}

fn get_u32(buf: &mut Bytes) -> Result<u32, SnapshotError> {
    if buf.remaining() < 4 {
        return Err(SnapshotError::Corrupt);
    }
    Ok(buf.get_u32())
}

fn get_bytes(buf: &mut Bytes) -> Result<Bytes, SnapshotError> {
    let len = get_u32(buf)? as usize;
    if buf.remaining() < len {
        return Err(SnapshotError::Corrupt);
    }
    Ok(buf.split_to(len))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn example() -> Snapshot {
        Snapshot {
            retained: vec![(
                Bytes::from_static(b"te.device.main.//.//"),
                Bytes::from_static(b"{\"@type\":\"device\"}"),
                1,
            )],
            sessions: vec![SavedSession {
                client_id: "tedge-mapper-c8y".into(),
                filters: vec![(Bytes::from_static(b"te/+/+/+/+/m/+"), 1)],
                queued: vec![SavedMessage {
                    topic: Bytes::from_static(b"te/device/main///m/env"),
                    payload: Bytes::from_static(b"{\"temp\":21}"),
                    qos: 1,
                    retain: false,
                }],
            }],
        }
    }

    #[test]
    fn saves_and_loads_retained_messages_and_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let path = Utf8Path::from_path(dir.path()).unwrap().join("mqtt.dat");
        assert_eq!(Snapshot::load(&path).unwrap(), Snapshot::default());
        example().save(&path).unwrap();
        assert_eq!(Snapshot::load(&path).unwrap(), example());
    }

    #[test]
    fn rejects_a_damaged_file() {
        let mut data = example().encode();
        let middle = data.len() / 2;
        data[middle] ^= 1;
        assert!(matches!(
            Snapshot::decode(&data),
            Err(SnapshotError::Corrupt)
        ));
        assert!(matches!(
            Snapshot::decode(&data[..10]),
            Err(SnapshotError::Corrupt)
        ));
    }
}
