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
    /// Session expiry interval in seconds; `u32::MAX` never expires
    pub expiry: u32,
    pub filters: Vec<SavedFilter>,
    /// Only written when the broker stops: after a crash it would be out of date
    pub exchanges: Option<Exchanges>,
}

/// The packet ids in use between a client and the broker, so that QoS 2
/// messages are not duplicated or lost when the broker is restarted
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Exchanges {
    /// The last packet id given to a message for the client
    pub last_pid: u16,
    /// QoS 2 publishes of the client that it has not released yet
    pub incoming: Vec<u16>,
    /// Messages sent to the client, in this order, and not yet fully acknowledged
    pub outgoing: Vec<SavedInflight>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SavedInflight {
    pub pid: u16,
    /// Its record in the journal, or 0
    pub seq: u64,
    /// PUBREL sent, waiting for PUBCOMP
    pub released: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedFilter {
    /// MQTT topic filter, `$share/<group>/` included
    pub filter: Bytes,
    /// The subscription options byte of MQTT 5: granted QoS, No Local,
    /// Retain As Published and Retain Handling
    pub options: u8,
    /// Subscription identifier, 0 for none
    pub sub_id: u32,
}

/// The QoS byte of a "queued message" that holds [Exchanges]. Early versions
/// saved queued messages with each session; later ones skip them, so they can
/// still read the file.
const EXCHANGES: u8 = 0xff;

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
            out.put_u8(3);
            put_bytes(&mut out, session.client_id.as_bytes());
            out.put_u32(session.expiry);
            out.put_u32(session.filters.len() as u32);
            for f in &session.filters {
                put_bytes(&mut out, &f.filter);
                out.put_u8(f.options);
                out.put_u32(f.sub_id);
            }
            out.put_u32(u32::from(session.exchanges.is_some()));
            if let Some(exchanges) = &session.exchanges {
                put_bytes(&mut out, b"");
                put_bytes(&mut out, &exchanges.encode());
                out.put_u8(EXCHANGES);
                out.put_u8(0);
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
                // 2: sessions of MQTT 3.1.1 clients, saved by earlier versions
                version @ (2 | 3) => {
                    let client_id = String::from_utf8(get_bytes(&mut buf)?.to_vec())
                        .map_err(|_| SnapshotError::Corrupt)?;
                    let expiry = match version {
                        2 => u32::MAX,
                        _ => get_u32(&mut buf)?,
                    };
                    let mut session = SavedSession {
                        client_id,
                        expiry,
                        ..SavedSession::default()
                    };
                    for _ in 0..get_u32(&mut buf)? {
                        let filter = get_bytes(&mut buf)?;
                        let options = get_u8(&mut buf)?;
                        let sub_id = match version {
                            2 => 0,
                            _ => get_u32(&mut buf)?,
                        };
                        session.filters.push(SavedFilter {
                            filter,
                            options,
                            sub_id,
                        });
                    }
                    for _ in 0..get_u32(&mut buf)? {
                        let _topic = get_bytes(&mut buf)?;
                        let payload = get_bytes(&mut buf)?;
                        let qos = get_u8(&mut buf)?;
                        let _retain = get_u8(&mut buf)?;
                        // Queued messages have a journal of their own
                        if qos == EXCHANGES {
                            session.exchanges = Some(Exchanges::decode(payload)?);
                        }
                    }
                    snapshot.sessions.push(session);
                }
                _ => return Err(SnapshotError::Corrupt),
            }
        }
        Ok(snapshot)
    }

    /// Writes the snapshot to `path` atomically and syncs it, unless the file
    /// has that content already: a session that subscribes again to what it
    /// was subscribed to, on every reconnect, costs no write
    pub fn save(&self, path: &Utf8Path) -> Result<(), SnapshotError> {
        let content = self.encode();
        if std::fs::read(path).is_ok_and(|saved| saved == content) {
            return Ok(());
        }
        Ok(crate::files::write_atomically(path, &content)?)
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

impl Exchanges {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.put_u16(self.last_pid);
        out.put_u32(self.incoming.len() as u32);
        for pid in &self.incoming {
            out.put_u16(*pid);
        }
        for m in &self.outgoing {
            out.put_u16(m.pid);
            out.put_u64(m.seq);
            out.put_u8(u8::from(m.released));
        }
        out
    }

    fn decode(mut buf: Bytes) -> Result<Exchanges, SnapshotError> {
        let mut exchanges = Exchanges {
            last_pid: get_u16(&mut buf)?,
            ..Exchanges::default()
        };
        for _ in 0..get_u32(&mut buf)? {
            exchanges.incoming.push(get_u16(&mut buf)?);
        }
        while buf.has_remaining() {
            let pid = get_u16(&mut buf)?;
            if buf.remaining() < 9 {
                return Err(SnapshotError::Corrupt);
            }
            exchanges.outgoing.push(SavedInflight {
                pid,
                seq: buf.get_u64(),
                released: buf.get_u8() == 1,
            });
        }
        Ok(exchanges)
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

fn get_u16(buf: &mut Bytes) -> Result<u16, SnapshotError> {
    if buf.remaining() < 2 {
        return Err(SnapshotError::Corrupt);
    }
    Ok(buf.get_u16())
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
                expiry: 3600,
                filters: vec![
                    SavedFilter {
                        filter: Bytes::from_static(b"te/+/+/+/+/m/+"),
                        options: 1,
                        sub_id: 0,
                    },
                    SavedFilter {
                        filter: Bytes::from_static(b"$share/g/te/+/+/+/+/cmd/+"),
                        options: 0x2e,
                        sub_id: 268_435_455,
                    },
                ],
                exchanges: Some(Exchanges {
                    last_pid: 65_535,
                    incoming: vec![7, 3],
                    outgoing: vec![
                        SavedInflight {
                            pid: 65_534,
                            seq: u64::MAX,
                            released: true,
                        },
                        SavedInflight {
                            pid: 1,
                            seq: 12,
                            released: false,
                        },
                    ],
                }),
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
    fn reads_sessions_saved_by_an_earlier_version() {
        let mut data = Vec::from(MAGIC);
        data.put_u8(2);
        put_bytes(&mut data, b"dev");
        data.put_u32(1);
        put_bytes(&mut data, b"cmd/#");
        data.put_u8(1);
        data.put_u32(0);
        let crc = crc32fast::hash(&data);
        data.put_u32(crc);
        assert_eq!(
            Snapshot::decode(&data).unwrap().sessions,
            vec![SavedSession {
                client_id: "dev".into(),
                expiry: u32::MAX,
                filters: vec![SavedFilter {
                    filter: Bytes::from_static(b"cmd/#"),
                    options: 1,
                    sub_id: 0,
                }],
                exchanges: None,
            }]
        );
    }

    #[test]
    fn skips_the_queued_messages_of_an_early_version() {
        let mut data = Vec::from(MAGIC);
        data.put_u8(3);
        put_bytes(&mut data, b"dev");
        data.put_u32(60);
        data.put_u32(0);
        data.put_u32(1);
        put_bytes(&mut data, b"cmd/a");
        put_bytes(&mut data, b"now");
        data.put_slice(&[1, 0]);
        let crc = crc32fast::hash(&data);
        data.put_u32(crc);
        assert_eq!(
            Snapshot::decode(&data).unwrap().sessions,
            vec![SavedSession {
                client_id: "dev".into(),
                expiry: 60,
                ..SavedSession::default()
            }]
        );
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
