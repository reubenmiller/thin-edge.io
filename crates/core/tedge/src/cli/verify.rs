use crate::command::BuildCommand;
use crate::command::Command;
use crate::log::MaybeFancy;
use camino::Utf8PathBuf;
use tedge_config::TEdgeConfig;
use tedge_signature::Purpose;
use tedge_signature::Signature;
use tedge_signature::SignatureError;
use tedge_signature::TrustedKeys;
use tedge_signature::TRUSTED_KEYS_DIR;
use tokio::io::AsyncReadExt;

/// Verify that a file was signed by somebody trusted for this kind of file
///
/// The name of the signer is printed, and the exit code is 0, if the file can be trusted.
/// The file is signed with: ssh-keygen -Y sign -n tedge-<PURPOSE> -f <KEY> <FILE>
#[derive(clap::Args, Debug, Eq, PartialEq)]
pub struct TEdgeVerifyOpt {
    /// The file to verify, or `-` to read it from the standard input
    file: Utf8PathBuf,

    /// What the file is used for, e.g. software, config or firmware
    ///
    /// The file must have been signed for this purpose, by a key trusted for it.
    #[clap(long)]
    purpose: Purpose,

    #[clap(flatten)]
    source: SignatureSource,

    /// Accept any file if `signature.required` does not list this purpose
    #[clap(long)]
    if_required: bool,

    /// The directory of the files `allowed_signers` and, optionally, `revoked_keys`
    #[clap(long, value_name = "DIR", default_value = TRUSTED_KEYS_DIR)]
    trusted_keys: Utf8PathBuf,
}

/// Where the signature is
#[derive(clap::Args, Debug, Eq, PartialEq)]
#[group(required = true, multiple = false)]
struct SignatureSource {
    /// The file written by ssh-keygen, e.g. package.deb.sig
    #[clap(long, value_name = "FILE")]
    signature: Option<Utf8PathBuf>,

    /// The URL of the file, ending with #sshsig=<SIGNATURE>
    #[clap(long)]
    url: Option<String>,

    /// The end of the file itself, which must be small enough to be loaded in memory
    #[clap(long)]
    attached: bool,
}

#[async_trait::async_trait]
impl BuildCommand for TEdgeVerifyOpt {
    async fn build_command(
        self,
        _config: &TEdgeConfig,
    ) -> Result<Box<dyn Command>, crate::ConfigError> {
        Ok(self.into_boxed())
    }
}

#[async_trait::async_trait]
impl Command for TEdgeVerifyOpt {
    fn description(&self) -> String {
        format!("verify the signature of '{}'", self.file)
    }

    async fn execute(&self, config: TEdgeConfig) -> Result<(), MaybeFancy<anyhow::Error>> {
        if self.if_required && !config.required_signatures().is_required_for(&self.purpose) {
            eprintln!(
                "Not verified: `signature.required` does not list '{}'",
                self.purpose
            );
            return Ok(());
        }
        let signer = self.verify().await.map_err(anyhow::Error::from)?;
        println!("{signer}");
        Ok(())
    }
}

impl TEdgeVerifyOpt {
    async fn verify(&self) -> Result<String, SignatureError> {
        let not_signed = || SignatureError::NotSigned {
            purpose: self.purpose.clone(),
        };
        let keys = TrustedKeys::new(&self.trusted_keys);

        if self.source.attached {
            let content = self.read_file().await?;
            let (content, signature) =
                Signature::split_attached(&content)?.ok_or_else(not_signed)?;
            return keys.verify_bytes(&self.purpose, &signature, content).await;
        }

        let signature = match (&self.source.signature, &self.source.url) {
            (Some(path), _) => {
                let text = tokio::fs::read_to_string(path).await;
                let text = text.map_err(|source| SignatureError::Unreadable {
                    path: path.clone(),
                    source,
                })?;
                Signature::from_armored(&text)?
            }
            (None, Some(url)) => Signature::from_url(url)?.ok_or_else(not_signed)?,
            (None, None) => return Err(not_signed()),
        };
        if self.file == "-" {
            let content = self.read_file().await?;
            keys.verify_bytes(&self.purpose, &signature, &content).await
        } else {
            keys.verify_file(&self.purpose, &signature, &self.file)
                .await
        }
    }

    async fn read_file(&self) -> Result<Vec<u8>, SignatureError> {
        let content = if self.file == "-" {
            let mut content = Vec::new();
            let read = tokio::io::stdin().read_to_end(&mut content).await;
            read.map(|_| content)
        } else {
            tokio::fs::read(&self.file).await
        };
        content.map_err(|source| SignatureError::Unreadable {
            path: self.file.clone(),
            source,
        })
    }
}
