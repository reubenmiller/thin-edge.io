//! One-time approvals of the operations which cannot carry a signature, e.g. a software update.
//!
//! An operation which is not approved is refused, along with its content.
//! Somebody allowed to approves this content with a signed shell command:
//!
//! ```text
//! command-guard approve c8y_SoftwareUpdate '{"device":"dev01","operation":{...}}'
//! ```
//!
//! The same operation is then accepted once, when it is sent again.
//! What is signed is the content and not a digest of it, because the refusal is read in the cloud,
//! where an attacker could show the content of an operation along with the digest of another one.

use crate::signature::sync_dir;
use anyhow::ensure;
use anyhow::Context;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use std::path::Path;
use std::path::PathBuf;

pub struct Approvals {
    pub state_dir: PathBuf,
}

impl Approvals {
    /// Records an approval, returning the path of its file
    ///
    /// The name of the file starts with the expiry, as for the nonces of the signatures,
    /// so both are removed the same way.
    pub fn approve(&self, operation: &str, digest: &str, expiry: u64) -> anyhow::Result<PathBuf> {
        ensure!(is_operation_name(operation), "Invalid operation");
        let is_digest = digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit());
        ensure!(
            is_digest,
            "Invalid digest: 64 hexadecimal digits are expected"
        );
        std::fs::create_dir_all(&self.state_dir)
            .with_context(|| format!("Failed to create '{}'", self.state_dir.display()))?;
        let name = format!(
            "{expiry}.approved.{operation}.{}",
            digest.to_ascii_lowercase()
        );
        let path = self.state_dir.join(name);
        std::fs::write(&path, "")
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
        Ok(path)
    }

    /// Uses up an approval of this operation, telling whether there was one
    pub fn take(&self, operation: &str, digest: &str, now: u64) -> anyhow::Result<bool> {
        let entries = match std::fs::read_dir(&self.state_dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err).context("Failed to read the approvals"),
        };
        let expected = format!("approved.{operation}.{digest}");
        for entry in entries {
            let path = entry?.path();
            let valid =
                expiry_of(&path).is_some_and(|(expiry, name)| expiry > now && name == expected);
            // Only one of two concurrent operations succeeds in removing the file
            if valid && std::fs::remove_file(&path).is_ok() {
                // Persisted, so the approval cannot be used again after a power cut
                sync_dir(&self.state_dir)?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// The expiry of a file of the state directory, and the rest of its name
pub fn expiry_of(path: &Path) -> Option<(u64, &str)> {
    let (expiry, name) = path.file_name()?.to_str()?.split_once('.')?;
    Some((expiry.parse().ok()?, name))
}

/// Whether a name can be used as is in a file name and in a shell command
pub fn is_operation_name(name: &str) -> bool {
    let is_valid = |b: u8| b.is_ascii_alphanumeric() || b"_-.".contains(&b);
    !name.is_empty() && !name.starts_with(['-', '.']) && name.bytes().all(is_valid)
}

/// The digest naming the approval of an operation, given its content
///
/// The keys of the JSON objects are sorted, so their order does not matter.
pub fn digest_of(operation: &str, content: &Value) -> String {
    let hash = Sha256::digest(format!("{operation}\n{content}"));
    hash.iter().map(|b| format!("{b:02x}")).collect()
}

/// The command which approves an operation, given its content
pub fn approval_command(operation: &str, content: &Value) -> String {
    let mut escaped = String::new();
    for c in content.to_string().chars() {
        // The JSON is a single-quoted argument of a shell command, so it must not contain any quote.
        // The other characters are escaped because the command is read before it is signed:
        // some are invisible, change the order of the text or look like another letter.
        if c == '\'' || !matches!(c, ' '..='~') {
            for unit in c.encode_utf16(&mut [0; 2]) {
                escaped.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            escaped.push(c);
        }
    }
    format!("command-guard approve {operation} '{escaped}'")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_approval_is_used_once() {
        let t = Setup::new("once");
        let digest = digest_of("software_update", &json!({"updateList": ["a"]}));
        assert!(!t.0.take("software_update", &digest, 10).unwrap());
        t.0.approve("software_update", &digest, 100).unwrap();
        assert!(!t.0.take("firmware_update", &digest, 10).unwrap());
        assert!(t.0.take("software_update", &digest, 10).unwrap());
        assert!(!t.0.take("software_update", &digest, 10).unwrap());
    }

    #[test]
    fn an_approval_expires() {
        let t = Setup::new("expires");
        let digest = digest_of("software_update", &json!({}));
        t.0.approve("software_update", &digest, 100).unwrap();
        assert!(!t.0.take("software_update", &digest, 100).unwrap());
    }

    #[test]
    fn refuses_an_approval_which_is_not_a_file_name() {
        let t = Setup::new("names");
        let digest = "0".repeat(64);
        for operation in ["../x", "", "-x", ".x", "a b", "a;b"] {
            assert!(t.0.approve(operation, &digest, 100).is_err());
        }
        assert!(t.0.approve("software_update", "../../x", 100).is_err());
    }

    #[test]
    fn the_digest_does_not_depend_on_the_order_of_the_fields() {
        let content = json!({"name": "a", "url": "u"});
        let digest = digest_of("x", &content);
        assert_eq!(digest, digest_of("x", &json!({"url": "u", "name": "a"})));
        assert_ne!(digest, digest_of("x", &json!({"url": "v", "name": "a"})));
        assert_ne!(digest, digest_of("y", &content));
    }

    #[test]
    fn the_approval_command_quotes_the_content() {
        let payload = json!({"name": "a'; reboot; '"});
        let command = approval_command("x", &payload);
        let content = command.strip_prefix("command-guard approve x '").unwrap();
        let content = content.strip_suffix('\'').unwrap();
        assert!(!content.contains('\''));
        let content: Value = serde_json::from_str(content).unwrap();
        assert_eq!(digest_of("x", &content), digest_of("x", &payload));
    }

    #[test]
    fn the_approval_command_shows_no_misleading_character() {
        // Reverses the text which follows, and a character out of the basic plane
        let payload = json!({"url": "https://example.com/\u{202e}gpj.sh", "é": "\u{1f600}"});
        let command = approval_command("x", &payload);
        assert!(command.is_ascii());
        assert!(command.contains(r"\u202egpj.sh"));
        let content = command.strip_prefix("command-guard approve x '").unwrap();
        let content: Value = serde_json::from_str(content.strip_suffix('\'').unwrap()).unwrap();
        assert_eq!(content, payload);
    }

    struct Setup(Approvals);

    impl Setup {
        fn new(name: &str) -> Self {
            let name = format!("command-guard-approval-{}-{name}", std::process::id());
            Setup(Approvals {
                state_dir: std::env::temp_dir().join(name),
            })
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            // The directory is only created by an approval
            let _ = std::fs::remove_dir_all(&self.0.state_dir);
        }
    }
}
