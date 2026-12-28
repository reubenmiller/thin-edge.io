use crate::Purpose;
use crate::Signature;
use crate::SignatureError;
use crate::TrustedKeys;
use camino::Utf8Path;
use tracing::info;

/// The purposes for which a device only accepts signed files, none by default
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RequiredSignatures {
    purposes: Vec<Purpose>,
    keys: TrustedKeys,
}

impl RequiredSignatures {
    pub fn new(purposes: Vec<Purpose>, keys: TrustedKeys) -> Self {
        RequiredSignatures { purposes, keys }
    }

    pub fn is_required_for(&self, purpose: &Purpose) -> bool {
        self.purposes.contains(purpose)
    }

    /// Checks a file against the signature held by one of the URLs it is known by
    ///
    /// The file is accepted if no signature is required for this purpose.
    pub async fn check(
        &self,
        purpose: &Purpose,
        file: &Utf8Path,
        urls: &[&str],
    ) -> Result<(), SignatureError> {
        if !self.is_required_for(purpose) {
            return Ok(());
        }
        let signature = urls
            .iter()
            .find_map(|url| Signature::from_url(url).transpose())
            .ok_or_else(|| SignatureError::NotSigned {
                purpose: purpose.clone(),
            })??;
        let signer = self.keys.verify_file(purpose, &signature, file).await?;
        info!("Accepted '{file}', signed by '{signer}' for the purpose '{purpose}'");
        Ok(())
    }
}
