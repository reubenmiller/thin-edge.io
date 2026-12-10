//! TLS, authentication and permissions, shared by the NATS and MQTT listeners
//!
//! Follows nats-server: users with passwords, a token, users picked by
//! client certificate (`verify_and_map`), `no_auth_user` for clients without
//! credentials, and publish/subscribe allow and deny lists of subjects.

use crate::config::AuthConfig;
use crate::config::Permissions;
use crate::config::Rules;
use crate::config::TlsConfig;
use crate::jetstream::api::subject_matches;
use anyhow::Context;
use camino::Utf8Path;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::CertificateDer;
use rustls::pki_types::PrivateKeyDer;
use rustls::server::WebPkiClientVerifier;
use rustls::RootCertStore;
use rustls::ServerConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio_rustls::TlsAcceptor;

/// TLS settings of a listener
#[derive(Clone)]
pub(crate) struct Tls {
    pub acceptor: TlsAcceptor,
    pub timeout: Duration,
    /// Client certificates are required
    pub verify: bool,
    /// The client certificate picks the user
    pub map_to_user: bool,
}

impl Tls {
    pub fn load(config: &TlsConfig) -> anyhow::Result<Tls> {
        let certs = CertificateDer::pem_file_iter(&config.cert_file)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
            .with_context(|| format!("Cannot read the certificate {}", config.cert_file))?;
        let key = PrivateKeyDer::from_pem_file(&config.key_file)
            .with_context(|| format!("Cannot read the private key {}", config.key_file))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .context("No TLS protocol versions available")?;
        let verify = config.verify || config.verify_and_map;
        let builder = match (&config.ca_file, verify) {
            (Some(ca_file), true) => {
                let mut roots = RootCertStore::empty();
                let cas = read_ca_certificates(ca_file)
                    .with_context(|| format!("Cannot read the CA certificates {ca_file}"))?;
                let (added, _) = roots.add_parsable_certificates(cas);
                anyhow::ensure!(added > 0, "No CA certificate found in {ca_file}");
                let verifier = WebPkiClientVerifier::builder_with_provider(roots.into(), provider)
                    .build()
                    .context("Cannot verify client certificates")?;
                builder.with_client_cert_verifier(verifier)
            }
            _ => builder.with_no_client_auth(),
        };
        let server = builder
            .with_single_cert(certs, key)
            .context("The certificate does not match the private key")?;
        Ok(Tls {
            acceptor: TlsAcceptor::from(Arc::new(server)),
            timeout: config.timeout,
            verify,
            map_to_user: config.verify_and_map,
        })
    }
}

/// The PEM encoded certificates in a file, or in the files of a directory
/// (as mosquitto's `capath`, such as /etc/ssl/certs)
fn read_ca_certificates(path: &Utf8Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    if !path.is_dir() {
        return Ok(CertificateDer::pem_file_iter(path)?.collect::<Result<Vec<_>, _>>()?);
    }
    let mut cas = Vec::new();
    for entry in path.read_dir_utf8()? {
        let file = entry?.into_path();
        if !file.is_file() {
            continue;
        }
        // Skip what is not a certificate, as mosquitto and OpenSSL do
        match CertificateDer::pem_file_iter(&file)
            .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        {
            Ok(certs) => cas.extend(certs),
            Err(e) => tracing::debug!("Ignoring {file}: {e}"),
        }
    }
    Ok(cas)
}

/// Names a client certificate can be mapped to a user by, in nats-server's
/// order: e-mail and DNS subject alternative names, then the subject in
/// RFC 2253 form (such as `CN=alice,O=Acme`)
pub(crate) fn certificate_identities(der: &[u8]) -> Vec<String> {
    use x509_parser::extensions::GeneralName;
    use x509_parser::prelude::FromDer;
    use x509_parser::prelude::X509Certificate;

    let Ok((_, cert)) = X509Certificate::from_der(der) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    if let Ok(Some(san)) = cert.subject_alternative_name() {
        for kind in [0, 1] {
            for name in &san.value.general_names {
                match (kind, name) {
                    (0, GeneralName::RFC822Name(email)) => names.push(email.to_string()),
                    (1, GeneralName::DNSName(dns)) => names.push(dns.to_string()),
                    _ => {}
                }
            }
        }
    }
    let registry = x509_parser::objects::oid_registry();
    let mut rdns: Vec<String> = cert
        .subject()
        .iter_rdn()
        .map(|rdn| {
            rdn.iter()
                .map(|attr| {
                    let name = x509_parser::objects::oid2abbrev(attr.attr_type(), registry)
                        .map(str::to_string)
                        .unwrap_or_else(|_| attr.attr_type().to_id_string());
                    format!("{name}={}", attr.as_str().unwrap_or_default())
                })
                .collect::<Vec<_>>()
                .join("+")
        })
        .collect();
    // RFC 2253 lists the most specific name first.
    rdns.reverse();
    if !rdns.is_empty() {
        names.push(rdns.join(","));
    }
    names
}

/// A password or token: compared, never logged
#[derive(Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(transparent)]
pub(crate) struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<secret>")
    }
}

/// What a client presented to authenticate
#[derive(Default)]
pub(crate) struct Credentials<'a> {
    pub user: Option<&'a str>,
    pub password: Option<&'a str>,
    pub token: Option<&'a str>,
    /// From [certificate_identities], if the client sent a certificate
    pub certificate: &'a [String],
}

pub(crate) struct User {
    pub name: String,
    password: Option<String>,
    pub permissions: Permissions,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Authorization Violation")]
pub(crate) struct AuthError;

/// Who may connect, and as whom
#[derive(Clone)]
pub(crate) struct Authenticator {
    users: HashMap<String, Arc<User>>,
    token: Option<String>,
    no_auth_user: Option<Arc<User>>,
    map_certificates: bool,
    /// Whether clients must authenticate at all
    required: bool,
    pub timeout: Duration,
}

impl Authenticator {
    /// Lets every client in without restrictions
    #[cfg(test)]
    pub fn open() -> Authenticator {
        Authenticator {
            users: HashMap::new(),
            token: None,
            no_auth_user: None,
            map_certificates: false,
            required: false,
            timeout: Duration::from_secs(2),
        }
    }

    pub fn new(
        config: Option<&AuthConfig>,
        no_auth_user: Option<&str>,
        map_certificates: bool,
    ) -> anyhow::Result<Authenticator> {
        let users: HashMap<String, Arc<User>> = config
            .map(|c| c.users.as_slice())
            .unwrap_or_default()
            .iter()
            .map(|u| {
                let user = User {
                    name: u.name.clone(),
                    password: u.password.clone(),
                    permissions: u.permissions.clone(),
                };
                (u.name.clone(), Arc::new(user))
            })
            .collect();
        let no_auth_user = match no_auth_user {
            Some(name) => Some(
                users
                    .get(name)
                    .cloned()
                    .with_context(|| format!("no_auth_user {name} is not a configured user"))?,
            ),
            None => None,
        };
        let token = config.and_then(|c| c.token.clone());
        Ok(Authenticator {
            required: !users.is_empty() || token.is_some() || map_certificates,
            users,
            token,
            no_auth_user,
            map_certificates,
            timeout: config.map_or(Duration::from_secs(2), |c| c.timeout),
        })
    }

    /// The same users and token, without `verify_and_map`: for clients
    /// whose certificates are checked by another listener's CA
    ///
    /// As nats-server, which maps the certificates of websocket clients only
    /// with the `websocket` block's own `verify_and_map`, a certificate
    /// trusted by a websocket listener never logs in as a user of the
    /// NATS or MQTT listener; its clients log in with passwords or tokens.
    /// Authentication stays required if it was: with `verify_and_map` and
    /// no other way to log in, no such client gets in.
    pub fn without_certificate_mapping(&self) -> Authenticator {
        Authenticator {
            map_certificates: false,
            ..self.clone()
        }
    }

    /// Whether clients must authenticate at all
    pub fn required(&self) -> bool {
        self.required
    }

    /// The user the client connects as; `None` means no restrictions
    pub fn authenticate(&self, creds: &Credentials) -> Result<Option<Arc<User>>, AuthError> {
        if !self.required() {
            return Ok(None);
        }
        if self.map_certificates {
            return creds
                .certificate
                .iter()
                .find_map(|name| self.users.get(name))
                .cloned()
                .map(Some)
                .ok_or(AuthError);
        }
        if let (Some(expected), Some(token)) = (&self.token, creds.token) {
            return if same(expected, token) {
                Ok(None)
            } else {
                Err(AuthError)
            };
        }
        if let Some(name) = creds.user {
            let user = self.users.get(name).ok_or(AuthError)?;
            return match (&user.password, creds.password) {
                (Some(expected), Some(password)) if same(expected, password) => {
                    Ok(Some(user.clone()))
                }
                _ => Err(AuthError),
            };
        }
        if creds.token.is_none() && creds.password.is_none() {
            if let Some(user) = &self.no_auth_user {
                return Ok(Some(user.clone()));
            }
        }
        Err(AuthError)
    }
}

/// Compares secrets in time independent of where they differ
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for (i, x) in a.iter().enumerate() {
        diff |= usize::from(x ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

impl User {
    pub fn may_publish(&self, subject: &[u8]) -> bool {
        allows(&self.permissions.publish, subject)
    }

    pub fn may_subscribe(&self, subject: &[u8]) -> bool {
        allows(&self.permissions.subscribe, subject)
    }

    /// Subjects this user must not receive, even through a subscription
    /// that was allowed (`foo.*` when `foo.secret` is denied)
    pub fn subscribe_deny(&self) -> &[String] {
        &self.permissions.subscribe.deny
    }
}

/// A subject (which may contain wildcards) is allowed if an allow pattern
/// covers it entirely and no deny pattern does
fn allows(rules: &Rules, subject: &[u8]) -> bool {
    let allowed = rules
        .allow
        .as_ref()
        .is_none_or(|allow| allow.iter().any(|p| covers(p.as_bytes(), subject)));
    allowed && !rules.deny.iter().any(|p| covers(p.as_bytes(), subject))
}

/// Whether every subject matched by `subject` is also matched by `pattern`
pub(crate) fn covers(pattern: &[u8], subject: &[u8]) -> bool {
    if !subject.contains(&b'*') && !subject.contains(&b'>') {
        return subject_matches(pattern, subject);
    }
    let mut p = pattern.split(|b| *b == b'.');
    let mut s = subject.split(|b| *b == b'.');
    loop {
        match (p.next(), s.next()) {
            (Some(b">"), Some(_)) => return true,
            (Some(b"*"), Some(t)) if t != b">" => {}
            (Some(a), Some(b)) if a == b && a != b"*" && a != b">" => {}
            (None, None) => return true,
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UserConfig;
    use camino::Utf8PathBuf;
    use pretty_assertions::assert_eq;

    #[test]
    fn client_certificates_can_be_checked_against_a_directory_of_cas() {
        let dir = tempfile::tempdir().unwrap();
        let dir_path = Utf8Path::from_path(dir.path()).unwrap();
        let ca = rcgen::generate_simple_self_signed(vec!["ca".into()]).unwrap();
        let server = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
        let cas = dir_path.join("cas");
        std::fs::create_dir(&cas).unwrap();
        std::fs::write(cas.join("ca.pem"), ca.cert.pem()).unwrap();
        std::fs::write(cas.join("README"), "not a certificate").unwrap();
        std::fs::write(dir_path.join("server.pem"), server.cert.pem()).unwrap();
        std::fs::write(
            dir_path.join("server.key"),
            server.signing_key.serialize_pem(),
        )
        .unwrap();
        let config = |ca_file: Utf8PathBuf| TlsConfig {
            cert_file: dir_path.join("server.pem"),
            key_file: dir_path.join("server.key"),
            ca_file: Some(ca_file),
            verify: true,
            verify_and_map: false,
            timeout: Duration::from_secs(2),
        };

        assert_eq!(read_ca_certificates(&cas).unwrap().len(), 1);
        assert!(Tls::load(&config(cas)).unwrap().verify);

        let empty = dir_path.join("empty");
        std::fs::create_dir(&empty).unwrap();
        let err = Tls::load(&config(empty)).err().unwrap();
        assert!(format!("{err:#}").contains("No CA certificate"), "{err:#}");
    }

    fn rules(allow: &[&str], deny: &[&str]) -> Rules {
        Rules {
            allow: Some(allow.iter().map(|s| s.to_string()).collect()),
            deny: deny.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn authenticator(token: Option<&str>, no_auth_user: Option<&str>) -> Authenticator {
        let config = AuthConfig {
            users: vec![
                UserConfig {
                    name: "alice".into(),
                    password: Some("pw".into()),
                    permissions: Permissions::default(),
                },
                UserConfig {
                    name: "guest".into(),
                    password: None,
                    permissions: Permissions::default(),
                },
            ],
            token: token.map(str::to_string),
            timeout: Duration::from_secs(2),
        };
        Authenticator::new(Some(&config), no_auth_user, false).unwrap()
    }

    fn name(result: Result<Option<Arc<User>>, AuthError>) -> Result<Option<String>, AuthError> {
        result.map(|u| u.map(|u| u.name.clone()))
    }

    #[test]
    fn wildcard_subscriptions_must_be_inside_an_allowed_pattern() {
        assert!(covers(b"te.>", b"te.device.*"));
        assert!(covers(b"te.*", b"te.x"));
        assert!(!covers(b"te.*", b"te.>"));
        assert!(!covers(b"te.>", b"te"));
        assert!(!covers(b"te.x", b"te.*"));
        assert!(covers(b">", b"*.a"));
        let r = rules(&["te.>"], &["te.secret.>"]);
        assert!(allows(&r, b"te.device.m"));
        assert!(!allows(&r, b"te.secret.key"));
        assert!(!allows(&r, b"other"));
        assert!(allows(&Rules::default(), b"anything.>"));
    }

    #[test]
    fn authenticates_users_tokens_and_anonymous_clients() {
        let auth = authenticator(None, Some("guest"));
        let creds = |user, password| Credentials {
            user,
            password,
            ..Credentials::default()
        };
        assert_eq!(
            name(auth.authenticate(&creds(Some("alice"), Some("pw")))),
            Ok(Some("alice".into()))
        );
        assert_eq!(
            name(auth.authenticate(&creds(Some("alice"), Some("px")))),
            Err(AuthError)
        );
        assert_eq!(
            name(auth.authenticate(&creds(Some("guest"), Some("")))),
            Err(AuthError)
        );
        assert_eq!(
            name(auth.authenticate(&creds(None, None))),
            Ok(Some("guest".into()))
        );

        let auth = authenticator(Some("t0ken"), None);
        let token = |token| Credentials {
            token,
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&token(Some("t0ken")))), Ok(None));
        assert_eq!(
            name(auth.authenticate(&token(Some("t0ke")))),
            Err(AuthError)
        );
        assert_eq!(name(auth.authenticate(&token(None))), Err(AuthError));
    }

    #[test]
    fn maps_a_certificate_to_a_user_by_its_names() {
        let config = AuthConfig {
            users: vec![UserConfig {
                name: "CN=alice".into(),
                password: None,
                permissions: Permissions::default(),
            }],
            token: None,
            timeout: Duration::from_secs(2),
        };
        let auth = Authenticator::new(Some(&config), None, true).unwrap();
        let ids = ["alice@example.com".to_string(), "CN=alice".to_string()];
        let creds = Credentials {
            certificate: &ids,
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&creds)), Ok(Some("CN=alice".into())));
        assert_eq!(
            name(auth.authenticate(&Credentials::default())),
            Err(AuthError)
        );
    }

    #[test]
    fn without_certificate_mapping_a_certificate_is_no_login_but_a_password_is() {
        let config = AuthConfig {
            users: vec![
                UserConfig {
                    name: "CN=alice".into(),
                    password: None,
                    permissions: Permissions::default(),
                },
                UserConfig {
                    name: "bob".into(),
                    password: Some("secret".into()),
                    permissions: Permissions::default(),
                },
            ],
            token: None,
            timeout: Duration::from_secs(2),
        };
        let mapping = Authenticator::new(Some(&config), None, true).unwrap();
        let auth = mapping.without_certificate_mapping();
        assert!(auth.required());
        let ids = ["CN=alice".to_string()];
        let alice = Credentials {
            certificate: &ids,
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&alice)), Err(AuthError));
        let bob = Credentials {
            user: Some("bob"),
            password: Some("secret"),
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&bob)), Ok(Some("bob".into())));
        // The original still maps certificates, and only them
        assert_eq!(
            name(mapping.authenticate(&alice)),
            Ok(Some("CN=alice".into()))
        );
        assert_eq!(name(mapping.authenticate(&bob)), Err(AuthError));

        // Only certificates could log in: nobody can without them
        let only_mapping = Authenticator::new(None, None, true)
            .unwrap()
            .without_certificate_mapping();
        assert!(only_mapping.required());
        assert_eq!(name(only_mapping.authenticate(&alice)), Err(AuthError));
        assert_eq!(
            name(only_mapping.authenticate(&Credentials::default())),
            Err(AuthError)
        );
    }

    #[test]
    fn open_when_no_authorization_is_configured() {
        let auth = Authenticator::new(None, None, false).unwrap();
        assert!(!auth.required());
        assert_eq!(name(auth.authenticate(&Credentials::default())), Ok(None));
    }
}
