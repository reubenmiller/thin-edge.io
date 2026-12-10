//! NKEYs: ed25519 public keys in nats' text form, and the nonce
//! challenge that NKEY and JWT users sign to authenticate
//!
//! A public key is base32 (RFC 4648, no padding) of a prefix byte that says
//! what the key is for, the 32 key bytes and a CRC-16 (XMODEM) in little
//! endian. INFO carries a nonce; CONNECT carries the public key and the
//! ed25519 signature of the nonce, in base64 (URL alphabet, no padding).

use base64::prelude::BASE64_STANDARD;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use base64::Engine;
use ring::signature::UnparsedPublicKey;
use ring::signature::ED25519;

/// What a key belongs to, from the first character of its text form
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum KeyKind {
    /// `O...`
    Operator,
    /// `A...`
    Account,
    /// `U...`
    User,
}

impl KeyKind {
    fn prefix_byte(self) -> u8 {
        match self {
            KeyKind::Operator => 14 << 3,
            KeyKind::Account => 0,
            KeyKind::User => 20 << 3,
        }
    }
}

/// An ed25519 public key
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct PublicKey {
    pub kind: KeyKind,
    key: [u8; 32],
}

impl std::fmt::Debug for PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.encode())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum NkeyError {
    #[error("invalid NKEY encoding")]
    Encoding,
    #[error("invalid NKEY checksum")]
    Checksum,
    #[error("not an NKEY of {0:?}")]
    Kind(KeyKind),
}

impl PublicKey {
    /// Decodes a public key of the given kind, such as `UDXU4R...`
    pub fn decode(text: &str, kind: KeyKind) -> Result<PublicKey, NkeyError> {
        let raw = base32_decode(text.trim()).ok_or(NkeyError::Encoding)?;
        let [prefix, key @ .., c0, c1]: [u8; 35] =
            raw.try_into().map_err(|_| NkeyError::Encoding)?;
        let body = &[&[prefix][..], &key[..]].concat();
        if crc16(body) != u16::from_le_bytes([c0, c1]) {
            return Err(NkeyError::Checksum);
        }
        if prefix != kind.prefix_byte() {
            return Err(NkeyError::Kind(kind));
        }
        Ok(PublicKey { kind, key })
    }

    #[cfg(test)]
    pub fn from_raw(kind: KeyKind, key: &[u8]) -> PublicKey {
        PublicKey {
            kind,
            key: key.try_into().unwrap(),
        }
    }

    /// The text form, as decoded
    pub fn encode(&self) -> String {
        let mut raw = vec![self.kind.prefix_byte()];
        raw.extend_from_slice(&self.key);
        let crc = crc16(&raw);
        raw.extend_from_slice(&crc.to_le_bytes());
        base32_encode(&raw)
    }

    /// Whether `signature` is this key's signature of `message`
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(&ED25519, &self.key)
            .verify(message, signature)
            .is_ok()
    }

    /// Checks a signature sent in CONNECT: base64, URL alphabet without
    /// padding as the client libraries send it, or the standard alphabet
    pub fn verify_encoded(&self, message: &[u8], signature: &str) -> bool {
        let sig = BASE64_URL_SAFE_NO_PAD
            .decode(signature.trim_end_matches('='))
            .or_else(|_| BASE64_STANDARD.decode(signature));
        sig.is_ok_and(|sig| self.verify(message, &sig))
    }
}

/// Nonces for the INFO of each connection: unpredictable to clients and
/// different for every connection, without storing them. A nonce is the
/// HMAC of the connection's id under a key made at start.
pub(crate) struct Nonces {
    key: ring::hmac::Key,
}

impl Nonces {
    pub fn new() -> Nonces {
        let rng = ring::rand::SystemRandom::new();
        let key = ring::hmac::Key::generate(ring::hmac::HMAC_SHA256, &rng)
            .expect("the system random number generator failed");
        Nonces { key }
    }

    /// 11 bytes, in base64 as nats-server sends them
    pub fn nonce(&self, client_id: u64) -> String {
        let tag = ring::hmac::sign(&self.key, &client_id.to_be_bytes());
        BASE64_URL_SAFE_NO_PAD.encode(&tag.as_ref()[..11])
    }
}

/// CRC-16/XMODEM, as nkeys uses
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

const BASE32: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.bytes() {
        let value = BASE32.iter().position(|b| *b == c)? as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    // Leftover bits must be zero padding of the last character
    (buffer == 0).then_some(out)
}

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(5) * 8);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in data {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(BASE32[((buffer >> bits) & 31) as usize] as char);
        }
        buffer &= (1 << bits) - 1;
    }
    if bits > 0 {
        out.push(BASE32[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::Ed25519KeyPair;
    use ring::signature::KeyPair;

    /// From the nats-server documentation (`nk -gen user -pubout`)
    const USER: &str = "UDXU4RCSJNZOIQHZNWXHXORDPRTGNJAHAHFRGZNEEJCPQTT2M7NLCNF4";

    #[test]
    fn decodes_and_encodes_user_keys() {
        let key = PublicKey::decode(USER, KeyKind::User).unwrap();
        assert_eq!(key.encode(), USER);
        assert_eq!(
            PublicKey::decode(USER, KeyKind::Account),
            Err(NkeyError::Kind(KeyKind::Account))
        );
        let mut corrupt = USER.to_string();
        corrupt.replace_range(10..11, "A");
        assert_eq!(
            PublicKey::decode(&corrupt, KeyKind::User),
            Err(NkeyError::Checksum)
        );
        assert_eq!(
            PublicKey::decode("U1", KeyKind::User),
            Err(NkeyError::Encoding)
        );
        assert_eq!(
            PublicKey::decode(&USER[..40], KeyKind::User),
            Err(NkeyError::Encoding)
        );
    }

    fn key_pair() -> (Ed25519KeyPair, PublicKey) {
        let rng = ring::rand::SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key = PublicKey {
            kind: KeyKind::User,
            key: pair.public_key().as_ref().try_into().unwrap(),
        };
        (pair, key)
    }

    #[test]
    fn verifies_signatures_of_a_nonce() {
        let (pair, key) = key_pair();
        let decoded = PublicKey::decode(&key.encode(), KeyKind::User).unwrap();
        assert_eq!(decoded, key);
        let nonces = Nonces::new();
        let nonce = nonces.nonce(7);
        assert_eq!(nonce.len(), 15);
        assert_eq!(nonce, nonces.nonce(7));
        assert_ne!(nonce, nonces.nonce(8));
        assert_ne!(nonce, Nonces::new().nonce(7));
        let sig = pair.sign(nonce.as_bytes());
        let url = BASE64_URL_SAFE_NO_PAD.encode(sig.as_ref());
        let std = BASE64_STANDARD.encode(sig.as_ref());
        assert!(decoded.verify_encoded(nonce.as_bytes(), &url));
        assert!(decoded.verify_encoded(nonce.as_bytes(), &std));
        assert!(!decoded.verify_encoded(nonces.nonce(8).as_bytes(), &url));
        assert!(!decoded.verify_encoded(nonce.as_bytes(), "not base64!"));
        let (_, other) = key_pair();
        assert!(!other.verify_encoded(nonce.as_bytes(), &url));
    }

    #[test]
    fn base32_round_trips() {
        for len in 0..12 {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(base32_decode(&base32_encode(&data)).unwrap(), data);
        }
        assert_eq!(base32_encode(b"foobar"), "MZXW6YTBOI");
        assert_eq!(base32_decode("MZXW6YTBOI").unwrap(), b"foobar");
        assert_eq!(base32_decode("mzxw"), None);
    }
}
