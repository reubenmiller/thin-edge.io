//! Verifies files signed with `ssh-keygen`

use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use base64::Engine;
use camino::Utf8PathBuf;
use std::process::Command;
use tedge_signature::Purpose;
use tedge_signature::RequiredSignatures;
use tedge_signature::Signature;
use tedge_signature::SignatureError;
use tedge_signature::TrustedKeys;
use tedge_test_utils::fs::TempTedgeDir;

#[tokio::test]
async fn gives_the_name_of_the_signer() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    let signer = t.verify(&Purpose::SOFTWARE, &signature).await.unwrap();
    assert_eq!(signer, "package-ci");
}

#[tokio::test]
async fn accepts_a_content_which_is_not_a_file() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    let keys = t.keys();
    let verified = keys.verify_bytes(&Purpose::SOFTWARE, &signature, b"content");
    assert_eq!(verified.await.unwrap(), "package-ci");
}

#[tokio::test]
async fn refuses_a_modified_file() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    t.write("file", "modified");
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(result, Err(SignatureError::NotValid { .. })));
}

#[tokio::test]
async fn refuses_the_signature_of_a_file_made_for_another_purpose() {
    let t = Setup::new();
    let signature = t.sign("admin", "tedge-config", "content");
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(result, Err(SignatureError::NotValid { .. })));
}

#[tokio::test]
async fn refuses_a_signer_who_is_not_trusted_for_this_purpose() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-config", "content");
    let result = t.verify(&Purpose::CONFIG, &signature).await;
    assert!(matches!(result, Err(SignatureError::NotValid { .. })));
}

#[tokio::test]
async fn refuses_a_key_which_is_not_listed() {
    let t = Setup::new();
    t.new_key("unknown");
    let signature = t.sign("unknown", "tedge-software", "content");
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(result, Err(SignatureError::UnknownKey(_))));
}

#[tokio::test]
async fn refuses_a_revoked_key() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    t.write("trust/revoked_keys", &t.read("ci.pub"));
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(result, Err(SignatureError::NotValid { .. })));
}

#[tokio::test]
async fn accepts_a_certificate_of_a_trusted_authority() {
    let t = Setup::new();
    t.new_key("ca");
    t.new_key("bob");
    t.ssh_keygen(&["-q", "-s", "ca", "-I", "bob", "-n", "bob", "bob.pub"]);
    let ca = t.read("ca.pub");
    t.write(
        "trust/allowed_signers",
        &format!("*@example.com,bob cert-authority,namespaces=\"tedge-software\" {ca}"),
    );
    t.write("file", "content");
    t.ssh_keygen(&[
        "-q",
        "-Y",
        "sign",
        "-n",
        "tedge-software",
        "-f",
        "bob-cert.pub",
        "file",
    ]);
    let signature = Signature::from_armored(&t.read("file.sig")).unwrap();
    let signer = t.verify(&Purpose::SOFTWARE, &signature).await.unwrap();
    assert_eq!(signer, "bob");
}

#[tokio::test]
async fn refuses_every_file_when_a_key_is_trusted_for_everything() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    let signers = t.read("trust/allowed_signers");
    t.write(
        "trust/allowed_signers",
        &format!("{signers}all {}", t.read("ci.pub")),
    );
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(
        result,
        Err(SignatureError::KeyWithoutPurpose { line: 4, .. })
    ));
}

#[tokio::test]
async fn refuses_every_file_when_no_key_is_configured() {
    let t = Setup::new();
    let signature = t.sign("ci", "tedge-software", "content");
    std::fs::remove_file(t.path("trust/allowed_signers")).unwrap();
    let result = t.verify(&Purpose::SOFTWARE, &signature).await;
    assert!(matches!(result, Err(SignatureError::Unreadable { .. })));
}

#[tokio::test]
async fn accepts_an_unsigned_file_when_no_signature_is_required() {
    let t = Setup::new();
    let required = RequiredSignatures::new(vec![Purpose::CONFIG], t.keys());
    let result = required
        .check(&Purpose::SOFTWARE, &t.path("file"), &["https://host/file"])
        .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn refuses_an_unsigned_file_when_a_signature_is_required() {
    let t = Setup::new();
    let required = RequiredSignatures::new(vec![Purpose::SOFTWARE], t.keys());
    let result = required
        .check(&Purpose::SOFTWARE, &t.path("file"), &["https://host/file"])
        .await;
    assert!(matches!(result, Err(SignatureError::NotSigned { .. })));
}

#[tokio::test]
async fn accepts_a_file_signed_in_one_of_its_urls() {
    let t = Setup::new();
    t.sign("ci", "tedge-software", "content");
    let base64: String = t
        .read("file.sig")
        .lines()
        .filter(|line| !line.starts_with('-'))
        .collect();
    let signature = base64::prelude::BASE64_STANDARD.decode(base64).unwrap();
    let url = format!(
        "https://host/file#sshsig={}",
        BASE64_URL_SAFE_NO_PAD.encode(signature)
    );
    let required = RequiredSignatures::new(vec![Purpose::SOFTWARE], t.keys());
    let result = required
        .check(&Purpose::SOFTWARE, &t.path("file"), &["http://proxy", &url])
        .await;
    assert!(result.is_ok(), "{result:?}");
}

struct Setup(TempTedgeDir);

impl Setup {
    /// `ci` is trusted for the software, and `admin` for the configuration and the software
    fn new() -> Self {
        let t = Setup(TempTedgeDir::new());
        t.0.dir("trust");
        t.new_key("ci");
        t.new_key("admin");
        let signers = format!(
            "# comment\npackage-ci namespaces=\"tedge-software\" {}admin namespaces=\"tedge-config,tedge-software\" {}",
            t.read("ci.pub"),
            t.read("admin.pub")
        );
        t.write("trust/allowed_signers", &signers);
        t
    }

    fn keys(&self) -> TrustedKeys {
        TrustedKeys::new(&self.path("trust"))
    }

    async fn verify(
        &self,
        purpose: &Purpose,
        signature: &Signature,
    ) -> Result<String, SignatureError> {
        let file = self.path("file");
        self.keys().verify_file(purpose, signature, &file).await
    }

    fn sign(&self, key: &str, namespace: &str, content: &str) -> Signature {
        self.write("file", content);
        self.ssh_keygen(&["-q", "-Y", "sign", "-n", namespace, "-f", key, "file"]);
        Signature::from_armored(&self.read("file.sig")).unwrap()
    }

    fn new_key(&self, name: &str) {
        self.ssh_keygen(&["-q", "-t", "ed25519", "-N", "", "-C", name, "-f", name]);
    }

    fn ssh_keygen(&self, args: &[&str]) {
        let output = Command::new("ssh-keygen")
            .args(args)
            .current_dir(self.0.path())
            .env_remove("SSH_AUTH_SOCK")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    }

    fn path(&self, name: &str) -> Utf8PathBuf {
        self.0.path().join(name)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap()
    }

    fn write(&self, name: &str, content: &str) {
        std::fs::write(self.path(name), content).unwrap()
    }
}
