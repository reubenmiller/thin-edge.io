use crate::Purpose;
use crate::Signature;
use crate::SignatureError;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::ffi::OsStr;
use std::io::Write;
use std::process::Output;
use std::process::Stdio;
use tempfile::NamedTempFile;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// The directory of the keys trusted by a device
///
/// It is not in `/etc/tedge`, nor a setting, as the user `tedge` can modify both.
pub const TRUSTED_KEYS_DIR: &str = "/etc/tedge-trust";

// Given with its path, so the answer does not depend on the PATH of the service
const SSH_KEYGEN: &str = "/usr/bin/ssh-keygen";

/// The keys trusted to sign files, and what each can sign
///
/// These are the files `allowed_signers` and, optionally, `revoked_keys` of a directory,
/// in the formats of OpenSSH.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrustedKeys {
    allowed_signers: Utf8PathBuf,
    revoked_keys: Utf8PathBuf,
}

impl Default for TrustedKeys {
    fn default() -> Self {
        Self::new(Utf8Path::new(TRUSTED_KEYS_DIR))
    }
}

enum Data<'a> {
    File(&'a Utf8Path),
    Bytes(&'a [u8]),
}

impl TrustedKeys {
    pub fn new(dir: &Utf8Path) -> Self {
        TrustedKeys {
            allowed_signers: dir.join("allowed_signers"),
            revoked_keys: dir.join("revoked_keys"),
        }
    }

    /// Returns the name of the signer of a file, or the reason to refuse this file
    ///
    /// The file is never loaded in memory.
    pub async fn verify_file(
        &self,
        purpose: &Purpose,
        signature: &Signature,
        file: &Utf8Path,
    ) -> Result<String, SignatureError> {
        self.verify(purpose, signature, Data::File(file)).await
    }

    /// Returns the name of the signer of this content, or the reason to refuse it
    pub async fn verify_bytes(
        &self,
        purpose: &Purpose,
        signature: &Signature,
        content: &[u8],
    ) -> Result<String, SignatureError> {
        self.verify(purpose, signature, Data::Bytes(content)).await
    }

    async fn verify(
        &self,
        purpose: &Purpose,
        signature: &Signature,
        data: Data<'_>,
    ) -> Result<String, SignatureError> {
        self.check_purposes().await?;
        let has_revoked_keys = tokio::fs::try_exists(&self.revoked_keys)
            .await
            .map_err(unreadable(&self.revoked_keys))?;
        let signature_file = write_temporary(signature.armored()).await?;

        let args = ["-Y", "find-principals"].map(OsStr::new);
        let found = self
            .ssh_keygen(&args, &signature_file, &Data::Bytes(b""))
            .await?;
        if !found.status.success() {
            return Err(SignatureError::UnknownKey(self.allowed_signers.clone()));
        }

        let namespace = purpose.namespace();
        for signer in String::from_utf8_lossy(&found.stdout).lines() {
            let mut args = ["-Y", "verify", "-n", &namespace, "-I", signer]
                .map(OsStr::new)
                .to_vec();
            if has_revoked_keys {
                args.extend([OsStr::new("-r"), self.revoked_keys.as_ref()]);
            }
            let verified = self.ssh_keygen(&args, &signature_file, &data).await?;
            if verified.status.success() {
                return if signature.is_security_key_untouched()? {
                    Err(SignatureError::NotTouched)
                } else {
                    Ok(signer.to_owned())
                };
            }
        }
        Err(SignatureError::NotValid {
            purpose: purpose.clone(),
        })
    }

    async fn ssh_keygen(
        &self,
        args: &[&OsStr],
        signature: &NamedTempFile,
        data: &Data<'_>,
    ) -> Result<Output, SignatureError> {
        let failed = |source| SignatureError::SshKeygen {
            program: SSH_KEYGEN,
            source,
        };
        let stdin = match data {
            Data::File(path) => tokio::fs::File::open(path)
                .await
                .map_err(unreadable(path))?
                .into_std()
                .await
                .into(),
            Data::Bytes(_) => Stdio::piped(),
        };
        let mut child = Command::new(SSH_KEYGEN)
            .args(args)
            .arg("-f")
            .arg(&self.allowed_signers)
            .arg("-s")
            .arg(signature.path())
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(failed)?;
        if let (Some(mut stdin), Data::Bytes(content)) = (child.stdin.take(), data) {
            // ssh-keygen does not read the content when it rejects the signature upfront.
            // Its exit status is what matters.
            let _ = stdin.write_all(content).await;
        }
        child.wait_with_output().await.map_err(failed)
    }

    /// Checks that no key is trusted for everything, which is what OpenSSH does without `namespaces`
    async fn check_purposes(&self) -> Result<(), SignatureError> {
        let path = &self.allowed_signers;
        let content = tokio::fs::read_to_string(path)
            .await
            .map_err(unreadable(path))?;
        for (i, line) in content.lines().enumerate() {
            let line = line.trim();
            if !line.is_empty() && !line.starts_with('#') && !has_namespaces(line) {
                return Err(SignatureError::KeyWithoutPurpose {
                    path: path.clone(),
                    line: i + 1,
                });
            }
        }
        Ok(())
    }
}

/// Tells whether a line of `allowed_signers` has the option `namespaces`
///
/// The options come after the names of the signer, and their values are the only ones to be quoted.
fn has_namespaces(line: &str) -> bool {
    let Some((_, options)) = line.split_once([' ', '\t']) else {
        return false;
    };
    let mut quoted = false;
    let options = options
        .trim_start()
        .split(|c: char| {
            quoted ^= c == '"';
            c.is_ascii_whitespace() && !quoted
        })
        .next()
        .unwrap_or_default();
    // Every other part is out of the quotes, and is the name of an option
    options
        .split('"')
        .step_by(2)
        .flat_map(|names| names.split(','))
        .any(|name| name.eq_ignore_ascii_case("namespaces="))
}

async fn write_temporary(content: String) -> Result<NamedTempFile, SignatureError> {
    tokio::task::spawn_blocking(move || {
        let mut file = NamedTempFile::new()?;
        file.write_all(content.as_bytes())?;
        file.flush()?;
        Ok(file)
    })
    .await
    .unwrap_or_else(|err| Err(std::io::Error::other(err)))
    .map_err(SignatureError::TemporaryFile)
}

fn unreadable(path: &Utf8Path) -> impl FnOnce(std::io::Error) -> SignatureError + '_ {
    |source| SignatureError::Unreadable {
        path: path.to_owned(),
        source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case(r#"ci namespaces="tedge-software" ssh-ed25519 AAAA"#, true; "only option")]
    #[test_case(r#"ci cert-authority,namespaces="a, b",valid-after="2026" ssh-ed25519 AAAA"#, true; "among options")]
    #[test_case("ci ssh-ed25519 AAAA", false; "no option")]
    #[test_case(r#"ci ssh-ed25519 AAAA namespaces="tedge-software""#, false; "in the comment")]
    #[test_case(r#"ci valid-after="namespaces=" ssh-ed25519 AAAA"#, false; "in the value of another option")]
    #[test_case(r#"namespaces="tedge-software""#, false; "no signer")]
    fn finds_what_a_key_is_trusted_for(line: &str, expected: bool) {
        assert_eq!(has_namespaces(line), expected);
    }
}
