use crate::SignatureError;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::GeneralPurpose;
use base64::engine::GeneralPurposeConfig;
use base64::prelude::BASE64_STANDARD;
use base64::Engine;

const BEGIN: &str = "-----BEGIN SSH SIGNATURE-----";
const END: &str = "-----END SSH SIGNATURE-----";

/// The first bytes of a signature, before the version of its format
const MAGIC: &[u8] = b"SSHSIG";

/// The name of the signature in the fragment of a URL
const URL_KEY: &str = "sshsig=";

const BASE64_URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// A signature made with `ssh-keygen -Y sign`, which has not been verified yet
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Signature(Vec<u8>);

impl Signature {
    /// Reads the content of a file written by `ssh-keygen -Y sign`
    pub fn from_armored(text: &str) -> Result<Self, SignatureError> {
        let base64: String = text
            .trim()
            .strip_prefix(BEGIN)
            .and_then(|text| text.strip_suffix(END))
            .ok_or(SignatureError::Malformed)?
            .split_ascii_whitespace()
            .collect();
        Self::from_bytes(BASE64_STANDARD.decode(base64))
    }

    /// Reads the signature given in the fragment of a URL, e.g. `https://host/file#sshsig=U1NIU0lH...`
    ///
    /// Returns `None` if this URL holds no signature.
    pub fn from_url(url: &str) -> Result<Option<Self>, SignatureError> {
        url.split_once('#')
            .and_then(|(_, fragment)| fragment.split('&').find_map(|s| s.strip_prefix(URL_KEY)))
            .map(|base64| Self::from_bytes(BASE64_URL.decode(base64)))
            .transpose()
    }

    /// Splits a file ending with its own signature into what is signed and this signature
    pub fn split_attached(content: &[u8]) -> Result<Option<(&[u8], Self)>, SignatureError> {
        let Some(start) = content
            .windows(BEGIN.len())
            .rposition(|window| window == BEGIN.as_bytes())
        else {
            return Ok(None);
        };
        let (content, signature) = content.split_at(start);
        let signature = std::str::from_utf8(signature).map_err(|_| SignatureError::Malformed)?;
        Ok(Some((content, Self::from_armored(signature)?)))
    }

    fn from_bytes(bytes: Result<Vec<u8>, base64::DecodeError>) -> Result<Self, SignatureError> {
        bytes
            .ok()
            .filter(|bytes| bytes.starts_with(MAGIC))
            .map(Signature)
            .ok_or(SignatureError::Malformed)
    }

    pub(crate) fn armored(&self) -> String {
        let base64 = BASE64_STANDARD.encode(&self.0);
        let mut text = format!("{BEGIN}\n");
        for (i, c) in base64.chars().enumerate() {
            if i > 0 && i % 70 == 0 {
                text.push('\n');
            }
            text.push(c);
        }
        text + "\n" + END + "\n"
    }

    /// Tells whether the signature was made with a security key which was not touched
    ///
    /// OpenSSH accepts such a signature, which a malware can request without the user noticing.
    pub(crate) fn is_security_key_untouched(&self) -> Result<bool, SignatureError> {
        const USER_PRESENT: u8 = 1;
        // The magic number and the version are followed by
        // the public key, the namespace, a reserved field and the name of the hash
        let mut rest = self.0.get(10..).ok_or(SignatureError::Malformed)?;
        for _ in 0..4 {
            (_, rest) = split_string(rest)?;
        }
        let (signature, _) = split_string(rest)?;
        let (algorithm, rest) = split_string(signature)?;
        if !algorithm.starts_with(b"sk-") && !algorithm.starts_with(b"webauthn-sk-") {
            return Ok(false);
        }
        let (_, rest) = split_string(rest)?;
        let flags = rest.first().ok_or(SignatureError::Malformed)?;
        Ok(flags & USER_PRESENT == 0)
    }
}

/// Splits a string of the SSH wire format, which starts with its length, from what follows
fn split_string(bytes: &[u8]) -> Result<(&[u8], &[u8]), SignatureError> {
    let (length, rest) = bytes
        .split_first_chunk::<4>()
        .ok_or(SignatureError::Malformed)?;
    rest.split_at_checked(u32::from_be_bytes(*length) as usize)
        .ok_or(SignatureError::Malformed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test]
    fn finds_the_signature_among_the_other_parts_of_a_url_fragment() {
        let url = format!(
            "https://host/a.deb?x=1#section&sshsig={}",
            BASE64_URL.encode(b"SSHSIG\xff\xfe")
        );
        let signature = Signature::from_url(&url).unwrap().unwrap();
        assert_eq!(signature.0, b"SSHSIG\xff\xfe");
    }

    #[test_case("https://host/a.deb"; "no fragment")]
    #[test_case("https://host/a.deb?sshsig=U1NIU0lH"; "query sent to the server")]
    #[test_case("https://host/a.deb#section"; "another fragment")]
    fn a_url_without_a_signature_is_not_an_error(url: &str) {
        assert_eq!(Signature::from_url(url).unwrap(), None);
    }

    #[test_case("https://host/a.deb#sshsig="; "empty")]
    #[test_case("https://host/a.deb#sshsig=%%%"; "not base64")]
    #[test_case("https://host/a.deb#sshsig=aGVsbG8"; "something else than a signature")]
    fn a_broken_signature_in_a_url_is_an_error(url: &str) {
        assert!(matches!(
            Signature::from_url(url),
            Err(SignatureError::Malformed)
        ));
    }

    #[test]
    fn splits_a_binary_file_from_the_signature_which_ends_it() {
        let signature = Signature(
            b"SSHSIG and more than 70 characters once in base64, for several lines".into(),
        );
        let mut file = b"\x00\xff binary".to_vec();
        file.extend(signature.armored().as_bytes());

        let (content, found) = Signature::split_attached(&file).unwrap().unwrap();

        assert_eq!(content, b"\x00\xff binary");
        assert_eq!(found, signature);
    }

    #[test]
    fn a_text_added_after_the_attached_signature_is_an_error() {
        let signature = Signature(b"SSHSIG".into());
        let file = format!("content\n{}reboot\n", signature.armored());
        assert!(Signature::split_attached(file.as_bytes()).is_err());
    }

    #[test_case(b"SSHSIG"; "no version")]
    #[test_case(b"SSHSIG\x00\x00\x00\x01\xff\xff\xff\xff"; "length out of range")]
    fn a_truncated_signature_is_an_error(bytes: &[u8]) {
        let signature = Signature(bytes.to_vec());
        assert!(signature.is_security_key_untouched().is_err());
    }

    #[test_case(0, true; "not touched")]
    #[test_case(1, false; "touched")]
    #[test_case(4, true; "only verified")]
    fn tells_whether_the_security_key_was_touched(flags: u8, untouched: bool) {
        let string = |bytes: &[u8]| [&(bytes.len() as u32).to_be_bytes()[..], bytes].concat();
        let signature = [
            string(b"sk-ssh-ed25519@openssh.com"),
            string(&[0; 64]),
            vec![flags, 0, 0, 0, 1],
        ]
        .concat();
        let bytes = [
            b"SSHSIG\x00\x00\x00\x01".to_vec(),
            string(b"key"),
            string(b"tedge-config"),
            string(b""),
            string(b"sha512"),
            string(&signature),
        ]
        .concat();
        assert_eq!(
            Signature(bytes).is_security_key_untouched().unwrap(),
            untouched
        );
    }
}
