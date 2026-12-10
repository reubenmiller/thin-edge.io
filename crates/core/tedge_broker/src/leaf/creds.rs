//! NATS credentials (`.creds` files): a user JWT and the user's nkey seed,
//! which signs the hub's nonce to prove the leaf holds the key

use anyhow::bail;
use anyhow::Context;
use base64::Engine;
use camino::Utf8Path;
use ring::signature::Ed25519KeyPair;

/// What a `.creds` file holds
pub(crate) struct Credentials {
    pub jwt: String,
    key: Ed25519KeyPair,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credentials")
            .field("jwt", &self.jwt)
            .finish_non_exhaustive()
    }
}

impl Credentials {
    pub fn load(path: &Utf8Path) -> anyhow::Result<Credentials> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read the credentials file {path}"))?;
        Credentials::parse(&text).with_context(|| format!("Invalid credentials file {path}"))
    }

    /// Reads the JWT and seed between their `-----BEGIN ...-----` and
    /// `------END ...------` lines, as the NATS clients do
    pub fn parse(text: &str) -> anyhow::Result<Credentials> {
        let mut jwt = None;
        let mut seed = None;
        let mut lines = text.lines().map(str::trim);
        while let Some(line) = lines.next() {
            if !line.starts_with("---") || !line.contains("BEGIN") {
                continue;
            }
            let value = lines.find(|l| !l.is_empty()).unwrap_or_default();
            if line.contains("JWT") {
                jwt = Some(value.to_string());
            } else if line.contains("SEED") {
                seed = Some(value.to_string());
            }
        }
        let jwt = jwt.context("no JWT in the credentials")?;
        let seed = seed.context("no nkey seed in the credentials")?;
        Ok(Credentials {
            jwt,
            key: key_pair(&seed)?,
        })
    }

    /// The signature of the hub's nonce, for CONNECT's `sig`
    pub fn sign(&self, nonce: &[u8]) -> String {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(self.key.sign(nonce).as_ref())
    }
}

/// nkey prefix of seeds: the first five bits of a decoded seed
const PREFIX_SEED: u8 = 18 << 3;

/// Decodes an nkey seed (`S...`): base32 of two prefix bytes, the 32-byte
/// ed25519 seed and a CRC-16
fn key_pair(seed: &str) -> anyhow::Result<Ed25519KeyPair> {
    let raw = base32_decode(seed.as_bytes()).context("the nkey seed is not base32")?;
    if raw.len() != 36 {
        bail!("the nkey seed has the wrong length");
    }
    let (body, crc) = raw.split_at(34);
    if crc16(body).to_le_bytes() != crc {
        bail!("the nkey seed has a bad checksum");
    }
    if body[0] & 0xf8 != PREFIX_SEED {
        bail!("the nkey is not a seed");
    }
    Ed25519KeyPair::from_seed_unchecked(&body[2..])
        .map_err(|_| anyhow::anyhow!("the nkey seed is not a valid ed25519 key"))
}

/// RFC 4648 base32 without padding, as nkeys use it
fn base32_decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for c in text {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'2'..=b'7' => c - b'2' + 26,
            _ => return None,
        };
        buffer = (buffer << 5) | u32::from(value);
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    Some(out)
}

/// CRC-16/XMODEM, the checksum of nkeys
fn crc16(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
    for b in data {
        crc ^= u16::from(*b) << 8;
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

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::KeyPair;
    use ring::signature::UnparsedPublicKey;
    use ring::signature::ED25519;

    /// A user seed made with the nkeys library (nkeys.CreateUser), and its public key
    const SEED: &str = "SUAD3LF2V6BMBSTES7B64TL7JXLU7OFOW4UTCUUW4NZOAMQSZN6HWM2SKY";
    const PUBLIC: &str = "UC6ZUSTAXZ2HJTOVAHNKBBPXMI6VAVZ6JMZPEKOPQC66XQJHFIJGHEIA";

    fn creds_file() -> String {
        format!(
            "-----BEGIN NATS USER JWT-----\neyJhbGciOiJlZDI1NTE5LW5rZXkifQ.e30.c2ln\n------END NATS USER JWT------\n\n\
************************* IMPORTANT *************************\nNKEY Seed printed below can be used to sign and prove identity.\n\n\
-----BEGIN USER NKEY SEED-----\n{SEED}\n------END USER NKEY SEED------\n\n*************************************************************\n"
        )
    }

    #[test]
    fn reads_the_jwt_and_the_seed_of_a_creds_file() {
        let creds = Credentials::parse(&creds_file()).unwrap();
        assert_eq!(creds.jwt, "eyJhbGciOiJlZDI1NTE5LW5rZXkifQ.e30.c2ln");
    }

    #[test]
    fn signs_the_nonce_with_the_users_key() {
        let creds = Credentials::parse(&creds_file()).unwrap();
        let sig = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(creds.sign(b"nonce"))
            .unwrap();

        // The public key in nkey form is the user prefix, the key and a CRC.
        let public = base32_decode(PUBLIC.as_bytes()).unwrap();
        assert_eq!(&public[1..33], creds.key.public_key().as_ref());
        UnparsedPublicKey::new(&ED25519, &public[1..33])
            .verify(b"nonce", &sig)
            .unwrap();
    }

    #[test]
    fn rejects_damaged_credentials() {
        let mut bad_crc = SEED.to_string();
        bad_crc.replace_range(10..11, if &SEED[10..11] == "A" { "B" } else { "A" });
        let public_key_as_seed = PUBLIC;
        for seed in [bad_crc.as_str(), public_key_as_seed, "SU0", "not base32!"] {
            let text = creds_file().replace(SEED, seed);
            assert!(Credentials::parse(&text).is_err(), "accepted {seed}");
        }
        assert!(Credentials::parse("-----BEGIN USER NKEY SEED-----\nSUAM\n").is_err());
    }

    #[test]
    fn computes_the_xmodem_crc() {
        assert_eq!(crc16(b"123456789"), 0x31c3);
    }
}
