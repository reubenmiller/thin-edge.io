//! Verifies that a command has been signed by somebody allowed to run it.
//!
//! The signature is an OpenSSH one (`ssh-keygen -Y sign`), sent as a comment after the command:
//!
//! ```text
//! uptime #sshsig:v1:<expiry>.<nonce>.<signature in base64>
//! uptime #sshsig:v2:<expiry, nonce, start of the public key and Ed25519 signature, in base64>
//! ```
//!
//! An OpenSSH signature holds the public key, or the whole certificate, of its author.
//! The second form is much shorter, as it leaves out what the device already knows.
//! It is only possible for an Ed25519 key which is listed in `allowed_signers`.
//!
//! What is signed is rebuilt here from the command, these fields and the id of this device.
//! So a signature is of no use for another command, on another device, twice, or once expired.
//!
//! The device runs the command along with its signature, as a check cannot modify an operation.
//! This is why a signature only holds characters without any meaning in a shell comment.

use crate::approval::expiry_of;
use anyhow::bail;
use anyhow::ensure;
use anyhow::Context;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Stdio;

pub const MARKER: &str = " #sshsig:";
const NAMESPACE: &str = "c8y-command";
const ED25519: &str = "ssh-ed25519";
/// The file of the state directory with the latest expiry of the nonces which have been removed
const FORGOTTEN: &str = "forgotten_until";
// Given with its path, so the answer does not depend on the PATH of the service running the check
const SSH_KEYGEN: &str = "/usr/bin/ssh-keygen";

/// The commands allowed for each role, a role being a principal of the SSH certificates
///
/// Either `*` for any command, an exact command, or a command followed by ` *` for any arguments.
/// The latter only accepts plain arguments: with `ls *`, the command `ls; reboot` is refused.
type Roles = BTreeMap<String, Vec<String>>;

pub struct Verifier {
    /// Holds `allowed_signers`, `roles.json` and, optionally, `revoked_keys`
    pub config_dir: PathBuf,
    /// Holds the nonces already used
    pub state_dir: PathBuf,
    /// The external id of the device the command is sent to
    pub device: String,
    /// The longest validity accepted, in seconds, which bounds how long the nonces are kept
    pub max_validity: u64,
}

#[derive(Debug, PartialEq)]
pub struct Signed {
    pub command: String,
    pub role: String,
}

struct Token<'a> {
    expiry: u64,
    nonce: Cow<'a, str>,
    signature: Signature<'a>,
}

enum Signature<'a> {
    /// The base64 of a signature in the format of OpenSSH
    OpenSsh(&'a str),
    Ed25519 {
        /// The first bytes of the public key, to find it in `allowed_signers`
        key_hint: [u8; 4],
        signature: [u8; 64],
    },
}

impl Verifier {
    /// Returns the command to run, without its signature, or the reason to refuse it
    pub fn verify(&self, text: &str, now: u64) -> anyhow::Result<Signed> {
        let (command, token) = text
            .rsplit_once(MARKER)
            .context("The command is not signed")?;
        let token = Token::parse(token.trim_end()).context("The signature is malformed")?;
        // The clock can go back, for instance on a device without a battery for it.
        // The nonces already forgotten must not become valid again.
        let forgotten = self.forgotten_until()?;
        ensure!(
            now.max(forgotten) < token.expiry,
            "The signature has expired"
        );
        ensure!(
            token.expiry - now <= self.max_validity,
            "The signature is valid for too long"
        );

        let roles = self.config_dir.join("roles.json");
        let roles: Roles = std::fs::read(&roles)
            .map_err(anyhow::Error::from)
            .and_then(|b| Ok(serde_json::from_slice(&b)?))
            .with_context(|| format!("Failed to read '{}'", roles.display()))?;

        std::fs::create_dir_all(&self.state_dir)
            .with_context(|| format!("Failed to create '{}'", self.state_dir.display()))?;
        let statement = statement(&self.device, token.expiry, &token.nonce, command);
        // The nonce has been checked to be a valid file name
        let path = self
            .state_dir
            .join(signature_file(token.expiry, &token.nonce));
        let mut signed_as = Vec::new();
        for signature in self.openssh_signatures(&token.signature)? {
            std::fs::write(&path, armored(&signature))
                .with_context(|| format!("Failed to write '{}'", path.display()))?;
            let roles = self.signer_roles(&path, &statement, &roles);
            // A leftover is harmless, and removed with the expired nonces as its name has an expiry
            let _ = std::fs::remove_file(&path);
            signed_as.extend(roles?);
        }

        ensure!(
            !signed_as.is_empty(),
            "The signature is not valid for this command and device"
        );
        if let Signature::OpenSsh(signature) = token.signature {
            ensure!(
                !is_security_key_untouched(signature)?,
                "The security key was not touched to sign this command"
            );
        }
        let role = signed_as
            .iter()
            .find(|role| roles[**role].iter().any(|rule| allows(rule, command)))
            .with_context(|| format!("The role {} does not allow this command", signed_as[0]))?;

        self.use_nonce(&token, now)?;
        Ok(Signed {
            command: command.to_string(),
            role: role.to_string(),
        })
    }

    /// The signature in the format of OpenSSH, for each key which might be the one of its author
    ///
    /// Finding a key here does not mean that it is trusted, which is only checked by OpenSSH.
    fn openssh_signatures(&self, signature: &Signature) -> anyhow::Result<Vec<String>> {
        let (key_hint, signature) = match signature {
            Signature::OpenSsh(signature) => return Ok(vec![signature.to_string()]),
            Signature::Ed25519 {
                key_hint,
                signature,
            } => (key_hint, signature),
        };
        let path = self.config_dir.join("allowed_signers");
        let allowed = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read '{}'", path.display()))?;
        let words: Vec<&str> = allowed.split_ascii_whitespace().collect();
        Ok(words
            .windows(2)
            .filter(|pair| pair[0] == ED25519)
            .filter_map(|pair| BASE64_STANDARD.decode(pair[1]).ok())
            // The public key itself comes last
            .filter(|key| key.len() == 51 && key[19..].starts_with(key_hint))
            .map(|key| openssh_signature(&key, signature))
            .collect())
    }

    /// The roles for which OpenSSH accepts the signature
    ///
    /// The names come from the configuration, and not from the certificate which is not trusted yet.
    fn signer_roles<'a>(
        &self,
        signature: &Path,
        statement: &str,
        roles: &'a Roles,
    ) -> anyhow::Result<Vec<&'a str>> {
        let revoked = self.config_dir.join("revoked_keys");
        let revoked = revoked.try_exists()?.then_some(revoked);
        let mut accepted = Vec::new();
        for role in roles.keys() {
            let mut command = Command::new(SSH_KEYGEN);
            command.args(["-Y", "verify", "-n", NAMESPACE, "-I", role, "-f"]);
            command
                .arg(self.config_dir.join("allowed_signers"))
                .arg("-s")
                .arg(signature);
            if let Some(revoked) = &revoked {
                command.arg("-r").arg(revoked);
            }
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .with_context(|| format!("Failed to run {SSH_KEYGEN}"))?;
            let mut stdin = child.stdin.take().context("No stdin")?;
            // ssh-keygen does not read the statement of a signature it rejects upfront.
            // Its exit status is what matters.
            let _ = stdin.write_all(statement.as_bytes());
            drop(stdin);
            if child.wait()?.success() {
                accepted.push(role.as_str());
            }
        }
        Ok(accepted)
    }

    /// The latest expiry of the nonces which have been removed
    fn forgotten_until(&self) -> anyhow::Result<u64> {
        let path = self.state_dir.join(FORGOTTEN);
        match std::fs::read_to_string(&path) {
            Ok(expiry) => expiry
                .parse()
                .with_context(|| format!("Invalid content of '{}'", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(0),
            Err(err) => Err(err).with_context(|| format!("Failed to read '{}'", path.display())),
        }
    }

    fn set_forgotten_until(&self, expiry: u64) -> anyhow::Result<()> {
        let path = self.state_dir.join(FORGOTTEN);
        // Replaced at once, as every command is refused if the content is invalid
        let new = self
            .state_dir
            .join(format!("{FORGOTTEN}.{}", std::process::id()));
        File::create(&new)
            .and_then(|mut file| {
                file.write_all(expiry.to_string().as_bytes())?;
                file.sync_all()
            })
            .and_then(|()| std::fs::rename(&new, &path))
            .with_context(|| format!("Failed to write '{}'", path.display()))?;
        sync_dir(&self.state_dir)
    }

    /// Records a nonce, failing if it has already been used
    fn use_nonce(&self, token: &Token, now: u64) -> anyhow::Result<()> {
        let mut expired = Vec::new();
        let mut forgotten = 0;
        for entry in std::fs::read_dir(&self.state_dir)? {
            let path = entry?.path();
            // The nonces and the approvals are kept until their expiry
            let Some((expiry, name)) = expiry_of(&path).filter(|(expiry, _)| *expiry <= now) else {
                continue;
            };
            // Neither an approval nor the file of a signature, whose names have another dot
            if name.bytes().all(|b| b.is_ascii_alphanumeric()) {
                forgotten = expiry.max(forgotten);
            }
            expired.push(path);
        }
        if forgotten > self.forgotten_until()? {
            self.set_forgotten_until(forgotten)?;
        }
        for path in expired {
            // Another command may have removed it meanwhile
            let _ = std::fs::remove_file(path);
        }
        let path = self
            .state_dir
            .join(format!("{}.{}", token.expiry, token.nonce));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            // Persisted, so the command cannot be replayed after a power cut
            Ok(file) => {
                file.sync_all()?;
                sync_dir(&self.state_dir)
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                bail!("The signature has already been used")
            }
            Err(err) => Err(err).with_context(|| format!("Failed to create '{}'", path.display())),
        }
    }
}

/// Persists the files created in a directory and removed from it, which syncing a file does not
pub fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("Failed to sync '{}'", dir.display()))
}

/// Removes the signature of a command, whether it is valid or not
///
/// Anything else than a well-formed signature is kept, as it could be run too.
pub fn without_signature(text: &str) -> &str {
    match text.rsplit_once(MARKER) {
        Some((command, token)) if Token::parse(token.trim_end()).is_some() => command,
        _ => text,
    }
}

impl<'a> Token<'a> {
    fn parse(token: &'a str) -> Option<Self> {
        match token.split_once(':')? {
            ("v1", token) => Self::parse_openssh(token),
            ("v2", token) => Self::parse_ed25519(token),
            _ => None,
        }
    }

    fn parse_ed25519(token: &str) -> Option<Self> {
        let bytes: [u8; 78] = BASE64_STANDARD.decode(token).ok()?.try_into().ok()?;
        let (expiry, rest) = bytes.split_first_chunk()?;
        let (nonce, rest) = rest.split_first_chunk::<6>()?;
        let (key_hint, signature) = rest.split_first_chunk()?;
        Some(Token {
            expiry: u32::from_be_bytes(*expiry).into(),
            nonce: nonce.iter().map(|b| format!("{b:02x}")).collect(),
            signature: Signature::Ed25519 {
                key_hint: *key_hint,
                signature: signature.try_into().ok()?,
            },
        })
    }

    fn parse_openssh(token: &'a str) -> Option<Self> {
        let (expiry, rest) = token.split_once('.')?;
        let (nonce, signature) = rest.split_once('.')?;
        let is_base64 = |b: u8| b.is_ascii_alphanumeric() || b"+/=".contains(&b);
        let valid = (12..=64).contains(&nonce.len())
            && nonce.bytes().all(|b| b.is_ascii_alphanumeric())
            && !signature.is_empty()
            && signature.bytes().all(is_base64);
        let expiry = expiry.parse().ok()?;
        valid.then_some(Token {
            expiry,
            nonce: nonce.into(),
            signature: Signature::OpenSsh(signature),
        })
    }
}

/// The text which is signed. The command comes last, so it cannot be taken for another field.
fn statement(device: &str, expiry: u64, nonce: &str, command: &str) -> String {
    format!("thin-edge-command-v1\ndevice:{device}\nexpires:{expiry}\nnonce:{nonce}\n\n{command}")
}

/// Rebuilds the signature `ssh-keygen -Y sign` has made with an Ed25519 key, in base64
///
/// The format is described in the file `PROTOCOL.sshsig` of OpenSSH.
fn openssh_signature(public_key: &[u8], signature: &[u8; 64]) -> String {
    let string = |bytes: &[u8]| {
        let len = u32::try_from(bytes.len()).expect("all these fields are short");
        [&len.to_be_bytes(), bytes].concat()
    };
    let blob = [
        b"SSHSIG".to_vec(),
        1u32.to_be_bytes().to_vec(),
        string(public_key),
        string(NAMESPACE.as_bytes()),
        string(b""),
        string(b"sha512"),
        string(&[string(ED25519.as_bytes()), string(signature)].concat()),
    ];
    BASE64_STANDARD.encode(blob.concat())
}

/// Tells if a signature comes from a security key or a passkey, without its user having touched it
///
/// `ssh-keygen -Y verify` accepts it, although a program can get one without the user noticing.
/// The formats are described in the files `PROTOCOL.sshsig` and `PROTOCOL.u2f` of OpenSSH.
fn is_security_key_untouched(signature: &str) -> anyhow::Result<bool> {
    const USER_PRESENT: u8 = 1;
    let blob = BASE64_STANDARD
        .decode(signature)
        .context("The signature is malformed")?;
    // "SSHSIG" and the version, then the public key, the namespace, a reserved field and the hash
    let mut rest = blob.get(10..).context("The signature is malformed")?;
    for _ in 0..4 {
        (_, rest) = split_string(rest)?;
    }
    let (signature, _) = split_string(rest)?;
    let (algorithm, rest) = split_string(signature)?;
    if !algorithm.starts_with(b"sk-") && !algorithm.starts_with(b"webauthn-sk-") {
        return Ok(false);
    }
    let (_, rest) = split_string(rest)?;
    let flags = rest.first().context("The signature is malformed")?;
    Ok(flags & USER_PRESENT == 0)
}

/// Takes a string of the SSH protocol, which starts with its length, from the start of `bytes`
fn split_string(bytes: &[u8]) -> anyhow::Result<(&[u8], &[u8])> {
    bytes
        .split_first_chunk()
        .and_then(|(len, rest)| rest.split_at_checked(u32::from_be_bytes(*len) as usize))
        .context("The signature is malformed")
}

/// The name of the file given to `ssh-keygen`, which starts with the expiry as for a nonce
fn signature_file(expiry: u64, nonce: &str) -> String {
    format!("{expiry}.{nonce}.sig")
}

fn armored(signature: &str) -> String {
    let mut text = "-----BEGIN SSH SIGNATURE-----\n".to_string();
    // Splitting the bytes of base64 text, which is ASCII only
    for line in signature.as_bytes().chunks(70) {
        text.push_str(&String::from_utf8_lossy(line));
        text.push('\n');
    }
    text + "-----END SSH SIGNATURE-----\n"
}

pub fn allows(rule: &str, command: &str) -> bool {
    if rule == "*" || rule == command {
        return true;
    }
    let Some(prefix) = rule.strip_suffix('*').filter(|p| p.ends_with(' ')) else {
        return false;
    };
    let is_plain = |c: char| c.is_ascii_alphanumeric() || " _./:=@,+-".contains(c);
    // A shell takes everything between two single quotes literally
    let mut quoted = false;
    let has_only_arguments = |args: &str| {
        args.chars().all(|c| {
            quoted ^= c == '\'';
            c == '\'' || is_plain(c) || (quoted && !c.is_control())
        })
    };
    command.strip_prefix(prefix).is_some_and(has_only_arguments) && !quoted
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::sync::atomic::Ordering;

    const NOW: u64 = 1_800_000_000;
    const NONCE: &str = "0123456789abcdef";

    #[test]
    fn accepts_a_signed_command_only_once() {
        let t = Setup::new();
        let text = t.sign("admin", "dev01", NOW + 60, NONCE, "echo 'a b' | wc -c");
        let expected = Signed {
            command: "echo 'a b' | wc -c".into(),
            role: "cmd-admin".into(),
        };
        assert_eq!(t.verifier.verify(&text, NOW).unwrap(), expected);
        assert_eq!(t.refusal(&text, NOW), "The signature has already been used");
    }

    #[test]
    fn accepts_what_the_client_has_signed_with_any_key() {
        let t = Setup::new();
        let now = std::time::SystemTime::now();
        let now = now.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let client = concat!(env!("CARGO_MANIFEST_DIR"), "/../client/sign-command.sh");
        for (key, format) in [("listed", "v2:"), ("admin-cert.pub", "v1:"), ("rsa", "v1:")] {
            let mut command = Command::new(client);
            command.args(["-k", key, "-d", "dev01", "echo a\necho \"é\""]);
            command.current_dir(&t.dir).env_remove("SSH_AUTH_SOCK");
            let text = String::from_utf8(command.output().unwrap().stdout).unwrap();

            assert!(text.contains(&format!("\n{MARKER}{format}")), "{text}");
            let signed = t.verifier.verify(&text, now).unwrap();
            assert_eq!(signed.command, "echo a\necho \"é\"\n");
            assert_eq!(signed.role, "cmd-admin");
        }
    }

    #[test]
    fn a_short_signature_is_as_strict_as_a_full_one() {
        let t = Setup::new();
        let nonce = "0123456789ab";
        let sign =
            |key, device, expiry, command| shortened(&t.sign(key, device, expiry, nonce, command));
        let invalid = "The signature is not valid for this command and device";
        let text = sign("listed", "dev01", NOW + 60, "uptime");
        for text in [
            text.replace("uptime", "reboot"),
            sign("listed", "dev02", NOW + 60, "uptime"),
            sign("rogue", "dev01", NOW + 60, "uptime"),
            // Trusted for its certificates only
            sign("ca", "dev01", NOW + 60, "uptime"),
        ] {
            assert_eq!(t.refusal(&text, NOW), invalid);
        }
        assert_eq!(t.refusal(&text, NOW + 60), "The signature has expired");
        assert!(t.verifier.verify(&text, NOW).is_ok());
        assert_eq!(t.refusal(&text, NOW), "The signature has already been used");
    }

    #[test]
    fn accepts_a_security_key_or_a_passkey_once_touched() {
        for name in ["ed25519_sk", "passkey"] {
            let (t, text) = signed_by_security_key(name);
            assert_eq!(t.verifier.verify(&text, NOW).unwrap().command, "uptime");
            assert_eq!(t.refusal(&text, NOW), "The signature has already been used");
        }
    }

    #[test]
    fn refuses_a_security_key_which_was_not_touched() {
        for name in ["ed25519_sk_not_touched", "passkey_not_touched"] {
            let (t, text) = signed_by_security_key(name);
            assert_eq!(
                t.refusal(&text, NOW),
                "The security key was not touched to sign this command"
            );
        }
    }

    #[test]
    fn a_revoked_key_cannot_use_a_short_signature() {
        let t = Setup::new();
        let text = shortened(&t.sign("listed", "dev01", NOW + 60, "0123456789ab", "uptime"));
        t.keygen(&["-k", "-f", "revoked_keys", "listed.pub"]);
        assert!(t.verifier.verify(&text, NOW).is_err());
    }

    #[test]
    fn refuses_an_unsigned_command() {
        assert_eq!(
            Setup::new().refusal("uptime", NOW),
            "The command is not signed"
        );
    }

    #[test]
    fn refuses_what_has_not_been_signed() {
        let t = Setup::new();
        let invalid = "The signature is not valid for this command and device";
        let text = t.sign("admin", "dev01", NOW + 60, NONCE, "uptime");
        assert_eq!(t.refusal(&text.replace("uptime", "reboot"), NOW), invalid);
        assert_eq!(t.refusal(&format!("id; {text}"), NOW), invalid);
        let later = text.replace(&(NOW + 60).to_string(), &(NOW + 90).to_string());
        assert_eq!(t.refusal(&later, NOW), invalid);
        assert_eq!(
            t.refusal(&text.replace(NONCE, "fedcba9876543210"), NOW),
            invalid
        );
        assert_eq!(
            t.refusal(&t.sign("admin", "dev02", NOW + 60, NONCE, "uptime"), NOW),
            invalid
        );
        // A key which is not certified by the CA
        assert_eq!(
            t.refusal(&t.sign("rogue", "dev01", NOW + 60, NONCE, "uptime"), NOW),
            invalid
        );
        // None of these attempts uses up the nonce
        assert!(t.verifier.verify(&text, NOW).is_ok());
    }

    #[test]
    fn refuses_an_expired_or_long_lived_signature() {
        let t = Setup::new();
        let text = t.sign("admin", "dev01", NOW + 60, NONCE, "uptime");
        assert_eq!(t.refusal(&text, NOW + 60), "The signature has expired");
        let text = t.sign("admin", "dev01", NOW + 3601, NONCE, "uptime");
        assert_eq!(t.refusal(&text, NOW), "The signature is valid for too long");
    }

    #[test]
    fn restricts_a_role_to_its_commands() {
        let t = Setup::new();
        let nonce = |i: u32| format!("{i:016}");
        for (i, command) in ["uptime", "journalctl -u tedge-agent -n 10"]
            .iter()
            .enumerate()
        {
            let text = t.sign("reader", "dev01", NOW + 60, &nonce(i as u32), command);
            assert_eq!(t.verifier.verify(&text, NOW).unwrap().role, "cmd-read");
        }
        for (i, command) in [
            "reboot",
            "uptime -p",
            "journalctl -n 1; reboot",
            "journalctl $(reboot)",
            "journalctl\nreboot",
        ]
        .iter()
        .enumerate()
        {
            let text = t.sign("reader", "dev01", NOW + 60, &nonce(100 + i as u32), command);
            assert_eq!(
                t.refusal(&text, NOW),
                "The role cmd-read does not allow this command"
            );
        }
    }

    #[test]
    fn refuses_a_malformed_signature() {
        let t = Setup::new();
        for token in [
            "",
            "v1:",
            "v1:1.2.3",
            "v1:x.0123456789abcdef.AAAA",
            "v1:1800000060.../../../etc/x.AAAA",
            "v1:1800000060.0123456789abcdef.A\nB",
            "v2:",
            "v2:AAAA",
            "v3:1800000060.0123456789abcdef.AAAA",
        ] {
            assert_eq!(
                t.refusal(&format!("uptime{MARKER}{token}"), NOW),
                "The signature is malformed"
            );
        }
    }

    #[test]
    fn forgets_the_nonces_once_expired() {
        let t = Setup::new();
        let first = t.sign("admin", "dev01", NOW + 60, NONCE, "uptime");
        t.verifier.verify(&first, NOW).unwrap();
        let second = t.sign("admin", "dev01", NOW + 160, "fedcba9876543210", "uptime");
        t.verifier.verify(&second, NOW + 100).unwrap();
        let state = &t.verifier.state_dir;
        assert!(!state.join(format!("{}.{NONCE}", NOW + 60)).exists());
        // The second nonce, and the expiry of the first one
        assert_eq!(std::fs::read_dir(state).unwrap().count(), 2);
    }

    #[test]
    fn a_forgotten_signature_cannot_be_used_when_the_clock_goes_back() {
        let t = Setup::new();
        let first = t.sign("admin", "dev01", NOW + 60, NONCE, "uptime");
        t.verifier.verify(&first, NOW).unwrap();
        let second = t.sign("admin", "dev01", NOW + 160, "fedcba9876543210", "uptime");
        t.verifier.verify(&second, NOW + 100).unwrap();
        assert_eq!(t.refusal(&first, NOW + 30), "The signature has expired");
    }

    #[test]
    fn what_an_interrupted_check_has_left_is_removed_once_expired() {
        let t = Setup::new();
        let state = &t.verifier.state_dir;
        std::fs::create_dir_all(state).unwrap();
        let left = state.join(signature_file(NOW + 60, NONCE));
        std::fs::write(&left, "").unwrap();
        let text = t.sign("admin", "dev01", NOW + 160, "fedcba9876543210", "uptime");
        t.verifier.verify(&text, NOW + 100).unwrap();
        assert!(!left.exists());
    }

    #[test]
    fn only_a_well_formed_signature_is_removed() {
        let token = "1800000060.0123456789abcdef.AAAA";
        let text = format!("uptime{MARKER}v1:{token}");
        assert_eq!(without_signature(&text), "uptime");
        let short = format!("uptime{MARKER}v2:{}", "A".repeat(104));
        assert_eq!(without_signature(&short), "uptime");
        for text in [
            "uptime".to_string(),
            format!("uptime{MARKER}v1:{token}\nreboot"),
            format!("uptime{MARKER}v1:{token}; reboot"),
        ] {
            assert_eq!(without_signature(&text), text);
        }
    }

    #[test]
    fn a_rule_accepts_quoted_arguments_but_no_shell_syntax() {
        let rule = "command-guard approve x *";
        assert!(allows(
            rule,
            r#"command-guard approve x '{"a":"$(b); c"}' --for 60"#
        ));
        assert!(!allows(rule, "command-guard approve x '{}'; reboot"));
        assert!(!allows(rule, "command-guard approve x '{}' '"));
        assert!(!allows(rule, "command-guard approve x \"$(reboot)\""));
        assert!(!allows(rule, "command-guard approve x 'a\nb'"));
    }

    /// Leaves out of a signature what the device already knows, as the client does
    fn shortened(text: &str) -> String {
        let (command, token) = text.split_once(MARKER).unwrap();
        let token = Token::parse(token).unwrap();
        let Signature::OpenSsh(signature) = token.signature else {
            panic!("already shortened");
        };
        let blob = BASE64_STANDARD.decode(signature).unwrap();
        let nonce = u64::from_str_radix(&token.nonce, 16).unwrap().to_be_bytes();
        let expiry = u32::try_from(token.expiry).unwrap().to_be_bytes();
        let key = &blob[14 + 19..][..4];
        let short = [&expiry, &nonce[2..], key, &blob[blob.len() - 64..]].concat();
        format!("{command}{MARKER}v2:{}", BASE64_STANDARD.encode(short))
    }

    /// The command `uptime`, signed with a simulated security key which is trusted
    fn signed_by_security_key(name: &str) -> (Setup, String) {
        let keys: BTreeMap<String, String> =
            serde_json::from_str(include_str!("../tests/security-keys.json")).unwrap();
        let t = Setup::new();
        t.write("allowed_signers", &keys["allowed_signers"]);
        (t, keys[name].clone())
    }

    /// A CA, with the certified keys `admin` and `reader`, the uncertified key `rogue`,
    /// and the keys `listed` and `rsa` which are trusted without any certificate
    struct Setup {
        dir: PathBuf,
        verifier: Verifier,
    }

    impl Setup {
        fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let id = COUNT.fetch_add(1, Ordering::Relaxed);
            let dir =
                std::env::temp_dir().join(format!("command-guard-{}-{id}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let t = Setup {
                verifier: Verifier {
                    config_dir: dir.clone(),
                    state_dir: dir.join("nonces"),
                    device: "dev01".to_string(),
                    max_validity: 3600,
                },
                dir,
            };
            for key in ["ca", "admin", "reader", "rogue", "listed"] {
                t.keygen(&["-t", "ed25519", "-N", "", "-f", key]);
            }
            t.keygen(&["-t", "rsa", "-N", "", "-f", "rsa"]);
            for (key, role) in [("admin", "cmd-admin"), ("reader", "cmd-read")] {
                t.keygen(&["-s", "ca", "-I", key, "-n", role, &format!("{key}.pub")]);
            }
            let [ca, listed, rsa] = ["ca.pub", "listed.pub", "rsa.pub"].map(|key| t.read(key));
            t.write(
                "allowed_signers",
                &format!(
                    "cmd-* cert-authority,namespaces=\"c8y-command\" {ca}\
                     cmd-admin namespaces=\"c8y-command\" {listed}\
                     cmd-admin namespaces=\"c8y-command\" {rsa}"
                ),
            );
            t.write(
                "roles.json",
                r#"{"cmd-admin": ["*"], "cmd-read": ["uptime", "journalctl *"]}"#,
            );
            t
        }

        fn sign(&self, key: &str, device: &str, expiry: u64, nonce: &str, command: &str) -> String {
            self.write("statement", &statement(device, expiry, nonce, command));
            let _ = std::fs::remove_file(self.dir.join("statement.sig"));
            let certificate = format!("{key}-cert.pub");
            let key = if self.dir.join(&certificate).exists() {
                &certificate
            } else {
                key
            };
            self.keygen(&["-Y", "sign", "-n", NAMESPACE, "-f", key, "statement"]);
            let armored = self.read("statement.sig");
            let signature: String = armored.lines().filter(|l| !l.starts_with('-')).collect();
            format!("{command}{MARKER}v1:{expiry}.{nonce}.{signature}")
        }

        fn refusal(&self, text: &str, now: u64) -> String {
            self.verifier.verify(text, now).unwrap_err().to_string()
        }

        fn keygen(&self, args: &[&str]) {
            let mut command = Command::new(SSH_KEYGEN);
            let output = command
                .arg("-q")
                .args(args)
                .current_dir(&self.dir)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.join(name)).unwrap()
        }

        fn write(&self, name: &str, content: &str) {
            std::fs::write(self.dir.join(name), content).unwrap();
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            std::fs::remove_dir_all(&self.dir).unwrap();
        }
    }
}
