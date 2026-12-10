//! TLS, authentication and permissions, shared by the NATS and MQTT listeners
//!
//! Follows nats-server: users with passwords (plain or bcrypt), a token,
//! NKEY users, users picked by client certificate (`verify_and_map`),
//! `no_auth_user` for clients without credentials, users in accounts, and
//! publish/subscribe allow and deny lists of subjects. MQTT can also take its
//! users from a mosquitto password file.

use crate::auth::account::Account;
use crate::auth::account::Accounts;
use crate::auth::config::ResponsePermission;
use crate::auth::nkey::KeyKind;
use crate::auth::nkey::Nonces;
use crate::auth::nkey::PublicKey;
use crate::auth::password::read_password_file;
use crate::auth::password::Password;
use crate::auth::verify::Login;
use crate::auth::verify::Verifier;
use crate::config::AuthConfig;
use crate::config::Permissions;
use crate::config::Rules;
use crate::config::TlsConfig;
use crate::config::UserConfig;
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
use tracing::debug;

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
    /// The public key of an NKEY user, its signature of `nonce`, and the
    /// nonce the broker sent in INFO
    pub nkey: Option<&'a str>,
    pub signature: Option<&'a str>,
    pub nonce: Option<&'a str>,
    /// A user JWT, in operator mode, signed with `signature` as for NKEYs
    pub jwt: Option<&'a str>,
}

pub(crate) struct User {
    pub name: String,
    password: Option<Password>,
    pub permissions: Permissions,
    pub account: Arc<Account>,
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("Authorization Violation")]
pub(crate) struct AuthError;

/// Who may connect, and as whom
#[derive(Clone)]
pub(crate) struct Authenticator {
    users: HashMap<String, Arc<User>>,
    nkeys: HashMap<PublicKey, Arc<User>>,
    token: Option<Password>,
    no_auth_user: Option<Arc<User>>,
    map_certificates: bool,
    /// Set by [Self::without_certificate_mapping] when certificates could
    /// log in: authentication stays required
    unmapped_certificates: bool,
    accounts: Arc<Accounts>,
    scope: Scope,
    /// Only users of [Accounts::home] may connect (MQTT)
    home_only: bool,
    nonces: Arc<Nonces>,
    /// Checks hashed passwords off the async runtime, and remembers results
    verifier: Arc<Verifier>,
    pub timeout: Duration,
}

/// Which users an [Authenticator] knows
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// NATS clients: the users of `authorization` in the global account,
    /// and the users of each account
    Nats,
    /// MQTT clients with the broker's users: as for NATS, but only users of
    /// the account of JetStream and MQTT may connect
    Mqtt,
    /// MQTT clients with users of their own (`mqtt.authorization`), which
    /// are in the account of JetStream and MQTT
    MqttOwn,
}

impl Authenticator {
    /// Lets every client in without restrictions
    #[cfg(test)]
    pub fn open() -> Authenticator {
        Authenticator::new(None, None, false, &Accounts::single(), Scope::Nats).unwrap()
    }

    /// The users of `config` and, depending on `scope`, those of the
    /// accounts. Without any users, clients need no credentials.
    pub fn new(
        config: Option<&AuthConfig>,
        no_auth_user: Option<&str>,
        map_certificates: bool,
        accounts: &Arc<Accounts>,
        scope: Scope,
    ) -> anyhow::Result<Authenticator> {
        let mut users: HashMap<String, Arc<User>> = HashMap::new();
        let mut nkeys: HashMap<PublicKey, Arc<User>> = HashMap::new();
        let mut add = |user: User, nkey: Option<&str>| -> anyhow::Result<()> {
            match nkey {
                Some(nkey) => {
                    let key = PublicKey::decode(nkey, KeyKind::User)
                        .with_context(|| format!("Invalid nkey {nkey}"))?;
                    anyhow::ensure!(
                        nkeys.insert(key, Arc::new(user)).is_none(),
                        "nkey {nkey} is configured twice"
                    );
                }
                None => {
                    let name = user.name.clone();
                    anyhow::ensure!(
                        users.insert(name.clone(), Arc::new(user)).is_none(),
                        "User {name} is configured twice"
                    );
                }
            }
            Ok(())
        };
        let from_config = |u: &UserConfig, account: &Arc<Account>| User {
            name: u.name.clone(),
            password: u.password.as_deref().map(Password::from_config),
            permissions: u.permissions.clone(),
            account: account.clone(),
        };
        let config_account = match scope {
            Scope::Nats | Scope::Mqtt => accounts.global(),
            Scope::MqttOwn => accounts.home(),
        };
        if let Some(config) = config {
            for u in &config.users {
                add(from_config(u, config_account), u.nkey.as_deref())?;
            }
            // As mosquitto: users of a password file may do anything
            if let Some(path) = &config.password_file {
                for (name, password) in read_password_file(path)? {
                    let user = User {
                        name,
                        password: Some(password),
                        permissions: Permissions::default(),
                        account: accounts.home().clone(),
                    };
                    add(user, None)?;
                }
            }
        }
        let account_users = match scope {
            Scope::Nats | Scope::Mqtt => accounts.users(),
            Scope::MqttOwn => &[],
        };
        for (account, account_users) in account_users {
            for u in account_users {
                add(from_config(u, account), u.nkey.as_deref())?;
            }
        }
        let no_auth_user = match no_auth_user {
            Some(name) => Some(
                users
                    .get(name)
                    .cloned()
                    .with_context(|| format!("no_auth_user {name} is not a configured user"))?,
            ),
            None => None,
        };
        let timeout = config.map_or(Duration::from_secs(2), |c| c.timeout);
        Ok(Authenticator {
            users,
            nkeys,
            token: config
                .and_then(|c| c.token.as_deref())
                .map(Password::from_config),
            no_auth_user,
            map_certificates,
            unmapped_certificates: false,
            accounts: accounts.clone(),
            scope,
            home_only: scope != Scope::Nats,
            nonces: Arc::new(Nonces::new()),
            verifier: Arc::new(Verifier::new(timeout)?),
            timeout,
        })
    }

    pub fn accounts(&self) -> &Arc<Accounts> {
        &self.accounts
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
            unmapped_certificates: self.map_certificates || self.unmapped_certificates,
            ..self.clone()
        }
    }

    /// Whether clients must authenticate at all
    pub fn required(&self) -> bool {
        !self.users.is_empty()
            || !self.nkeys.is_empty()
            || self.token.is_some()
            || self.map_certificates
            || self.unmapped_certificates
            || self.operator_mode()
    }

    /// Users authenticate with JWTs
    fn operator_mode(&self) -> bool {
        self.accounts.operator().is_some() && self.scope != Scope::MqttOwn
    }

    /// Whether INFO must carry a nonce for clients to sign
    pub fn nonce_required(&self) -> bool {
        !self.nkeys.is_empty() || self.operator_mode()
    }

    /// The nonce for a connection's INFO
    pub fn nonce(&self, client_id: u64) -> String {
        self.nonces.nonce(client_id)
    }

    /// The user the client connects as; `None` means no restrictions, in
    /// the global account
    ///
    /// Hashed passwords are checked on the blocking thread pool, so this can
    /// wait, at most for the authentication timeout to start the check.
    pub async fn authenticate(
        &self,
        creds: &Credentials<'_>,
    ) -> Result<Option<Arc<User>>, AuthError> {
        let user = self.find_user(creds).await?;
        // Without any users, every client is let in, in the home account
        if self.home_only && self.required() {
            let account = user.as_ref().map_or(self.accounts.global(), |u| &u.account);
            if !Arc::ptr_eq(account, self.accounts.home()) {
                return Err(AuthError);
            }
        }
        Ok(user)
    }

    async fn find_user(&self, creds: &Credentials<'_>) -> Result<Option<Arc<User>>, AuthError> {
        if !self.required() {
            return Ok(None);
        }
        if self.operator_mode() {
            return self.authenticate_jwt(creds).map(Some);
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
        if let Some(nkey) = creds.nkey {
            let key = PublicKey::decode(nkey, KeyKind::User).map_err(|_| AuthError)?;
            let user = self.nkeys.get(&key).ok_or(AuthError)?;
            let (Some(nonce), Some(signature)) = (creds.nonce, creds.signature) else {
                return Err(AuthError);
            };
            return if key.verify_encoded(nonce.as_bytes(), signature) {
                Ok(Some(user.clone()))
            } else {
                Err(AuthError)
            };
        }
        if let (Some(expected), Some(token)) = (&self.token, creds.token) {
            return if self.verifier.verify(Login::Token, expected, token).await {
                Ok(None)
            } else {
                Err(AuthError)
            };
        }
        if let Some(name) = creds.user {
            let user = self.users.get(name).ok_or(AuthError)?;
            return match (&user.password, creds.password) {
                (Some(expected), Some(password))
                    if self
                        .verifier
                        .verify(Login::User(name), expected, password)
                        .await =>
                {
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

    /// A user with a JWT signed by a trusted account
    fn authenticate_jwt(&self, creds: &Credentials) -> Result<Arc<User>, AuthError> {
        // MQTT clients send the JWT of a bearer token user as their password,
        // as for nats-server.
        let jwt = creds
            .jwt
            .or(creds.password.filter(|p| p.starts_with("eyJ")));
        let (Some(operator), Some(jwt)) = (self.accounts.operator(), jwt) else {
            return Err(AuthError);
        };
        match operator.authenticate(jwt, creds.nonce, creds.signature) {
            Ok((name, account, permissions)) => {
                let account = self.accounts.by_name(&account).ok_or(AuthError)?;
                Ok(Arc::new(User {
                    name,
                    password: None,
                    permissions,
                    account: account.clone(),
                }))
            }
            Err(e) => {
                debug!("Rejecting a user JWT: {e:#}");
                Err(AuthError)
            }
        }
    }
}

impl User {
    pub fn responses(&self) -> Option<ResponsePermission> {
        self.permissions.responses
    }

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
                    nkey: None,
                    permissions: Permissions::default(),
                },
                UserConfig {
                    name: "guest".into(),
                    password: None,
                    nkey: None,
                    permissions: Permissions::default(),
                },
            ],
            token: token.map(str::to_string),
            timeout: Duration::from_secs(2),
            password_file: None,
        };
        Authenticator::new(
            Some(&config),
            no_auth_user,
            false,
            &Accounts::single(),
            Scope::Nats,
        )
        .unwrap()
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

    #[tokio::test]
    async fn authenticates_users_tokens_and_anonymous_clients() {
        let auth = authenticator(None, Some("guest"));
        let creds = |user, password| Credentials {
            user,
            password,
            ..Credentials::default()
        };
        assert_eq!(
            name(auth.authenticate(&creds(Some("alice"), Some("pw"))).await),
            Ok(Some("alice".into()))
        );
        assert_eq!(
            name(auth.authenticate(&creds(Some("alice"), Some("px"))).await),
            Err(AuthError)
        );
        assert_eq!(
            name(auth.authenticate(&creds(Some("guest"), Some(""))).await),
            Err(AuthError)
        );
        assert_eq!(
            name(auth.authenticate(&creds(None, None)).await),
            Ok(Some("guest".into()))
        );

        let auth = authenticator(Some("t0ken"), None);
        let token = |token| Credentials {
            token,
            ..Credentials::default()
        };
        assert_eq!(
            name(auth.authenticate(&token(Some("t0ken"))).await),
            Ok(None)
        );
        assert_eq!(
            name(auth.authenticate(&token(Some("t0ke"))).await),
            Err(AuthError)
        );
        assert_eq!(name(auth.authenticate(&token(None)).await), Err(AuthError));
    }

    #[tokio::test]
    async fn maps_a_certificate_to_a_user_by_its_names() {
        let config = AuthConfig {
            users: vec![UserConfig {
                name: "CN=alice".into(),
                password: None,
                nkey: None,
                permissions: Permissions::default(),
            }],
            token: None,
            timeout: Duration::from_secs(2),
            password_file: None,
        };
        let auth = Authenticator::new(Some(&config), None, true, &Accounts::single(), Scope::Nats)
            .unwrap();
        let ids = ["alice@example.com".to_string(), "CN=alice".to_string()];
        let creds = Credentials {
            certificate: &ids,
            ..Credentials::default()
        };
        assert_eq!(
            name(auth.authenticate(&creds).await),
            Ok(Some("CN=alice".into()))
        );
        assert_eq!(
            name(auth.authenticate(&Credentials::default()).await),
            Err(AuthError)
        );
    }

    #[tokio::test]
    async fn authenticates_nkey_users_by_a_signature_of_the_nonce() {
        use crate::auth::jwt::tests::Key;
        let key = Key::new(KeyKind::User);
        let config: crate::config::BrokerConfig = format!(
            "authorization {{ users: [{{nkey: {}}}, {{user: a, password: \"$2y$04$kbdr2Pz3gwt0a/fSHOtF1uyWT/qB3uwRJ4h4LhK7unVjmokENM.J6\"}}] }}",
            key.public
        )
        .parse()
        .unwrap();
        let auth = Authenticator::new(
            config.auth.as_ref(),
            None,
            false,
            &Accounts::single(),
            Scope::Nats,
        )
        .unwrap();
        assert!(auth.nonce_required());
        let nonce = auth.nonce(1);
        let sig = key.sign(nonce.as_bytes());
        let creds = |nonce, sig| Credentials {
            nkey: Some(&key.public),
            nonce,
            signature: sig,
            ..Credentials::default()
        };
        assert_eq!(
            name(auth.authenticate(&creds(Some(&nonce), Some(&sig))).await),
            Ok(Some(key.public.clone()))
        );
        let other = auth.nonce(2);
        assert_eq!(
            name(auth.authenticate(&creds(Some(&other), Some(&sig))).await),
            Err(AuthError)
        );
        assert_eq!(
            name(auth.authenticate(&creds(Some(&nonce), None)).await),
            Err(AuthError)
        );

        // bcrypt: a hash from `htpasswd -bnBC 4 a pw`; the second check is
        // answered from the cache of verified passwords
        let password = |pw| Credentials {
            user: Some("a"),
            password: Some(pw),
            ..Credentials::default()
        };
        for _ in 0..2 {
            assert_eq!(
                name(auth.authenticate(&password("pw")).await),
                Ok(Some("a".into()))
            );
            assert_eq!(
                name(auth.authenticate(&password("px")).await),
                Err(AuthError)
            );
        }
    }

    #[tokio::test]
    async fn mqtt_takes_only_users_of_the_jetstream_account() {
        let config: crate::config::BrokerConfig = r#"
            accounts {
              JS { users: [{user: js, password: js}], jetstream: enabled }
              OTHER { users: [{user: other, password: other}] }
            }
            authorization { users: [{user: global, password: global}] }
        "#
        .parse()
        .unwrap();
        let accounts = Accounts::new(&config).unwrap();
        let auth = |scope| {
            Authenticator::new(config.auth.as_ref(), None, false, &accounts, scope).unwrap()
        };
        async fn login(auth: &Authenticator, user: &str) -> Result<Option<String>, AuthError> {
            auth.authenticate(&Credentials {
                user: Some(user),
                password: Some(user),
                ..Credentials::default()
            })
            .await
            .map(|u| u.map(|u| u.account.name.clone()))
        }
        let nats = auth(Scope::Nats);
        assert_eq!(login(&nats, "js").await, Ok(Some("JS".into())));
        assert_eq!(login(&nats, "other").await, Ok(Some("OTHER".into())));
        assert_eq!(login(&nats, "global").await, Ok(Some("$G".into())));
        let mqtt = auth(Scope::Mqtt);
        assert_eq!(login(&mqtt, "js").await, Ok(Some("JS".into())));
        assert_eq!(login(&mqtt, "other").await, Err(AuthError));
        assert_eq!(login(&mqtt, "global").await, Err(AuthError));
        // mqtt.authorization users are in the JetStream account
        let own = auth(Scope::MqttOwn);
        assert_eq!(login(&own, "global").await, Ok(Some("JS".into())));
        assert_eq!(login(&own, "js").await, Err(AuthError));
    }

    #[tokio::test]
    async fn without_certificate_mapping_a_certificate_is_no_login_but_a_password_is() {
        let config = AuthConfig {
            users: vec![
                UserConfig {
                    name: "CN=alice".into(),
                    password: None,
                    nkey: None,
                    permissions: Permissions::default(),
                },
                UserConfig {
                    name: "bob".into(),
                    password: Some("secret".into()),
                    nkey: None,
                    permissions: Permissions::default(),
                },
            ],
            token: None,
            password_file: None,
            timeout: Duration::from_secs(2),
        };
        let mapping =
            Authenticator::new(Some(&config), None, true, &Accounts::single(), Scope::Nats)
                .unwrap();
        let auth = mapping.without_certificate_mapping();
        assert!(auth.required());
        let ids = ["CN=alice".to_string()];
        let alice = Credentials {
            certificate: &ids,
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&alice).await), Err(AuthError));
        let bob = Credentials {
            user: Some("bob"),
            password: Some("secret"),
            ..Credentials::default()
        };
        assert_eq!(name(auth.authenticate(&bob).await), Ok(Some("bob".into())));
        // The original still maps certificates, and only them
        assert_eq!(
            name(mapping.authenticate(&alice).await),
            Ok(Some("CN=alice".into()))
        );
        assert_eq!(name(mapping.authenticate(&bob).await), Err(AuthError));

        // Only certificates could log in: nobody can without them
        let only_mapping = Authenticator::new(None, None, true, &Accounts::single(), Scope::Nats)
            .unwrap()
            .without_certificate_mapping();
        assert!(only_mapping.required());
        assert_eq!(
            name(only_mapping.authenticate(&alice).await),
            Err(AuthError)
        );
        assert_eq!(
            name(only_mapping.authenticate(&Credentials::default()).await),
            Err(AuthError)
        );
    }

    #[tokio::test]
    async fn open_when_no_authorization_is_configured() {
        let auth = Authenticator::new(None, None, false, &Accounts::single(), Scope::Nats).unwrap();
        assert!(!auth.required());
        assert_eq!(
            name(auth.authenticate(&Credentials::default()).await),
            Ok(None)
        );
    }
}
