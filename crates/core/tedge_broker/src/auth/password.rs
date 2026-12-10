//! Passwords as nats-server and mosquitto store them
//!
//! - nats-server: plain text, or a bcrypt hash (`$2a$11$...`, as
//!   `nats server passwd` writes it)
//! - mosquitto password files (`mosquitto_passwd`): `user:$7$...`
//!   (PBKDF2-SHA512, mosquitto 2.0) or `user:$6$...` (salted SHA-512,
//!   mosquitto 1.x), and bcrypt

use anyhow::Context;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use camino::Utf8Path;
use std::num::NonZeroU32;

/// A stored password, compared with what a client sends
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Password {
    Plain(String),
    Bcrypt(String),
    /// mosquitto's `$7$<iterations>$<salt>$<hash>`
    Pbkdf2Sha512 {
        iterations: NonZeroU32,
        salt: Vec<u8>,
        hash: Vec<u8>,
    },
    /// mosquitto's `$6$<salt>$<hash>`: SHA-512 of the password and the salt
    Sha512 {
        salt: Vec<u8>,
        hash: Vec<u8>,
    },
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Password::Plain(_) => "<plain password>",
            Password::Bcrypt(_) => "<bcrypt hash>",
            Password::Pbkdf2Sha512 { .. } => "<PBKDF2-SHA512 hash>",
            Password::Sha512 { .. } => "<SHA-512 hash>",
        })
    }
}

impl Password {
    /// A password from the nats-server configuration: a bcrypt hash if it
    /// looks like one, plain text otherwise
    pub fn from_config(text: &str) -> Password {
        if is_bcrypt(text) {
            Password::Bcrypt(text.to_string())
        } else {
            Password::Plain(text.to_string())
        }
    }

    /// A hash from a mosquitto password file
    pub fn from_mosquitto(text: &str) -> anyhow::Result<Password> {
        if is_bcrypt(text) {
            return Ok(Password::Bcrypt(text.to_string()));
        }
        let parts: Vec<&str> = text.split('$').collect();
        let b64 = |s: &str| {
            BASE64_STANDARD
                .decode(s)
                .context("invalid base64 in the hash")
        };
        match parts.as_slice() {
            ["", "7", iterations, salt, hash] => Ok(Password::Pbkdf2Sha512 {
                iterations: iterations
                    .parse()
                    .context("invalid number of PBKDF2 iterations")?,
                salt: b64(salt)?,
                hash: b64(hash)?,
            }),
            ["", "6", salt, hash] => Ok(Password::Sha512 {
                salt: b64(salt)?,
                hash: b64(hash)?,
            }),
            ["", "argon2id", ..] => anyhow::bail!(
                "argon2id hashes are not supported; hash the password with `mosquitto_passwd -H sha512-pbkdf2`"
            ),
            _ => anyhow::bail!("not a mosquitto password hash ($6$ or $7$) or a bcrypt hash"),
        }
    }

    /// Whether checking this password costs enough CPU time to be done off
    /// the async runtime (bcrypt and PBKDF2 are slow by design)
    pub fn is_slow(&self) -> bool {
        matches!(self, Password::Bcrypt(_) | Password::Pbkdf2Sha512 { .. })
    }

    /// Whether `password` is this password
    pub fn verify(&self, password: &str) -> bool {
        match self {
            Password::Plain(expected) => same(expected.as_bytes(), password.as_bytes()),
            Password::Bcrypt(hash) => bcrypt::verify(password, hash).unwrap_or(false),
            Password::Pbkdf2Sha512 {
                iterations,
                salt,
                hash,
            } => ring::pbkdf2::verify(
                ring::pbkdf2::PBKDF2_HMAC_SHA512,
                *iterations,
                salt,
                password.as_bytes(),
                hash,
            )
            .is_ok(),
            Password::Sha512 { salt, hash } => {
                let mut ctx = ring::digest::Context::new(&ring::digest::SHA512);
                ctx.update(password.as_bytes());
                ctx.update(salt);
                same(ctx.finish().as_ref(), hash)
            }
        }
    }
}

/// As nats-server: `$2`, an optional variant letter, `$`, two digits of cost, `$`
fn is_bcrypt(text: &str) -> bool {
    let b = text.as_bytes();
    let rest = match b {
        [b'$', b'2', b'$', rest @ ..] => rest,
        [b'$', b'2', b'a' | b'b' | b'x' | b'y', b'$', rest @ ..] => rest,
        _ => return false,
    };
    matches!(rest, [c1, c2, b'$', ..] if c1.is_ascii_digit() && c2.is_ascii_digit())
}

/// Compares secrets in time independent of where they differ
pub(crate) fn same(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= usize::from(x ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

/// The users of a mosquitto password file: `user:hash` lines; empty lines
/// and lines starting with `#` are skipped
pub(crate) fn read_password_file(path: &Utf8Path) -> anyhow::Result<Vec<(String, Password)>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("Cannot read the password file {path}"))?;
    parse_password_file(&text).with_context(|| format!("Invalid password file {path}"))
}

fn parse_password_file(text: &str) -> anyhow::Result<Vec<(String, Password)>> {
    let mut users = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() || line.starts_with('#') {
            continue;
        }
        let (user, hash) = line
            .split_once(':')
            .with_context(|| format!("line {}: expected user:hash", n + 1))?;
        if !hash.starts_with('$') {
            anyhow::bail!(
                "line {}: the password of {user} is not hashed; hash it with `mosquitto_passwd -U`",
                n + 1
            );
        }
        let password =
            Password::from_mosquitto(hash).with_context(|| format!("line {}: {user}", n + 1))?;
        users.push((user.to_string(), password));
    }
    Ok(users)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written by mosquitto_passwd 2.1 (`-H sha512-pbkdf2`): alice/s3cret, bob/"pa:ss w"
    const MOSQUITTO_FILE: &str = "\
# users\n\
alice:$7$1000$GdU8u3V78y393U9iH9s06pn3qIHTdu1AZ2c1J9qFCJCvBkXNp55YwK6BY/BRoCiTGpEexPUWBUdu64nmgxOyNg==$QNgBD9YfFVZue6KQfLBxx1rLsIa/toxPEdgjQH4oVykxaJAcXbzwWjHQ0HcVkz6ERGR2x0sqQxBlG4wchzTgug==\n\
\n\
bob:$7$1000$UrCu1fyJgUk0wGYqKEUI3RraIHlbLKyY4YDTQYEHMHq8+e3VnsUhkBJ7KQ/j9z0p6wDlyUhbmjmaHDffQwx4qw==$BBfHAS+PSTP+8zghIEALEqrrs+4HbFCWsS+yerUIKCSO377AMGFxDVNkVQybb2GwwHqNxRZTZnwD/N24Y/noBA==\n";

    #[test]
    fn verifies_mosquitto_pbkdf2_hashes() {
        let users = parse_password_file(MOSQUITTO_FILE).unwrap();
        assert_eq!(users.len(), 2);
        let (alice, pw) = &users[0];
        assert_eq!(alice, "alice");
        assert!(pw.verify("s3cret"));
        assert!(!pw.verify("s3cret "));
        assert!(!pw.verify(""));
        assert!(users[1].1.verify("pa:ss w"));
        assert!(!users[1].1.verify("s3cret"));
    }

    #[test]
    fn verifies_mosquitto_sha512_hashes() {
        // $6$: SHA-512 over the password followed by the salt
        let salt = b"0123456789abcdef";
        let mut input = b"pw".to_vec();
        input.extend_from_slice(salt);
        let hash = ring::digest::digest(&ring::digest::SHA512, &input);
        let line = format!(
            "u:$6${}${}",
            BASE64_STANDARD.encode(salt),
            BASE64_STANDARD.encode(hash.as_ref())
        );
        let users = parse_password_file(&line).unwrap();
        assert!(users[0].1.verify("pw"));
        assert!(!users[0].1.verify("px"));
    }

    #[test]
    fn rejects_plain_text_and_unknown_hashes_in_a_password_file() {
        let err = parse_password_file("u:plain").unwrap_err();
        assert!(format!("{err:#}").contains("not hashed"), "{err:#}");
        let err = parse_password_file("u:$argon2id$v=19$m=65536,t=3,p=4$abc$def").unwrap_err();
        assert!(format!("{err:#}").contains("argon2id"), "{err:#}");
        let err = parse_password_file("u:$7$x$abc$def").unwrap_err();
        assert!(format!("{err:#}").contains("iterations"), "{err:#}");
        assert!(parse_password_file("no colon").is_err());
    }

    #[test]
    fn verifies_bcrypt_hashes_of_every_variant() {
        // From `htpasswd -bnBC 5 u secret`, and the same hash as $2a$ and $2y$
        let hash = "$2y$05$9lZkOC/fa/JIftN5X6owZ.OmX6QZkgWzJYVzJR9k.Ow8rfmC2m1YK";
        for prefix in ["$2y$", "$2a$", "$2b$"] {
            let variant = format!("{prefix}{}", &hash[4..]);
            let pw = Password::from_config(&variant);
            assert!(matches!(pw, Password::Bcrypt(_)), "{variant}");
            assert!(pw.verify("secret"), "{variant}");
            assert!(!pw.verify("Secret"), "{variant}");
        }
        assert!(Password::from_mosquitto(hash).unwrap().verify("secret"));
    }

    #[test]
    fn only_bcrypt_looking_passwords_are_hashes() {
        assert!(is_bcrypt("$2a$11$abc"));
        assert!(is_bcrypt("$2$04$abc"));
        assert!(!is_bcrypt("$2c$11$abc"));
        assert!(!is_bcrypt("$2a$1$abc"));
        assert!(!is_bcrypt("s3cret"));
        let plain = Password::from_config("$notbcrypt");
        assert!(!plain.is_slow());
        assert!(Password::from_config("$2a$11$abc").is_slow());
        assert!(plain.verify("$notbcrypt"));
    }

    #[test]
    fn compares_in_constant_time_any_length() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abcd"));
        assert!(!same(b"abcd", b"abc"));
        assert!(!same(b"", b"a"));
    }
}
