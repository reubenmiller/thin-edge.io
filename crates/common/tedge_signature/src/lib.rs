//! Verifies that a file was signed by somebody trusted for this kind of file
//!
//! The signatures are the ones of OpenSSH (`ssh-keygen -Y sign`), and are verified by OpenSSH.
//! The [Purpose] of a file is part of its signature,
//! so the signature of a configuration file is not valid for a software package.

mod keys;
mod purpose;
mod required;
mod signature;

pub use keys::TrustedKeys;
pub use keys::TRUSTED_KEYS_DIR;
pub use purpose::InvalidPurpose;
pub use purpose::Purpose;
pub use required::RequiredSignatures;
pub use signature::Signature;

use camino::Utf8PathBuf;

/// The reason why a file is refused
#[derive(Debug, thiserror::Error)]
pub enum SignatureError {
    #[error("The file is not signed, and a signature is required for the purpose '{purpose}'")]
    NotSigned { purpose: Purpose },

    #[error("The signature is malformed")]
    Malformed,

    #[error("The key of the signature is not listed in '{0}'")]
    UnknownKey(Utf8PathBuf),

    #[error(
        "The signature is not valid: either the file has been modified, \
         or its signer is not trusted for the purpose '{purpose}'"
    )]
    NotValid { purpose: Purpose },

    #[error("The security key was not touched to sign this file")]
    NotTouched,

    #[error("Line {line} of '{path}' has no `namespaces` option, so its key would be trusted for everything")]
    KeyWithoutPurpose { path: Utf8PathBuf, line: usize },

    #[error("Failed to read '{path}': {source}")]
    Unreadable {
        path: Utf8PathBuf,
        source: std::io::Error,
    },

    #[error("Failed to write the signature to a temporary file: {0}")]
    TemporaryFile(#[source] std::io::Error),

    #[error("Failed to run {program}: {source}")]
    SshKeygen {
        program: &'static str,
        source: std::io::Error,
    },
}
