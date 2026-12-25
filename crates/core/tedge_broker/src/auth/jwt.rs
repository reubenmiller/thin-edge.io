//! Decentralized authentication: operator, account and user JWTs
//!
//! As nats-server in operator mode: the configuration trusts an operator
//! (`operator: <JWT or file>`), and the accounts are account JWTs signed by
//! the operator or one of its signing keys, given by a resolver:
//!
//! ```text
//! operator: /etc/tedge/nats/operator.jwt
//! system_account: ADXJ...
//! resolver: MEMORY
//! resolver_preload: {
//!   ADXJ...: eyJ0eXAiOiJKV1Qi...
//! }
//! ```
//!
//! or `resolver: { type: full, dir: /var/lib/tedge-broker/jwt }`, whose
//! `<account>.jwt` files are read at start. Clients connect with a user JWT
//! signed by an account (or one of its signing keys) and sign the nonce of
//! INFO with the user's key, as with `nats.UserCredentials`.
//!
//! JWTs are `<header>.<claims>.<signature>` in base64 (URL alphabet, no
//! padding), signed with ed25519 by the key in `iss`.

use crate::auth::config::AccountConfig;
use crate::auth::config::ExportConfig;
use crate::auth::config::ExportKind;
use crate::auth::config::ImportConfig;
use crate::auth::config::ResponsePermission;
use crate::auth::config::ResponseType;
use crate::auth::config::DEFAULT_RESPONSE_THRESHOLD;
use crate::auth::nkey::KeyKind;
use crate::auth::nkey::PublicKey;
use crate::config::Permissions;
use crate::config::Rules;
use anyhow::Context;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use base64::Engine;
use camino::Utf8PathBuf;
use serde::Deserialize;
use std::collections::HashMap;
use std::time::Duration;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;
use tracing::warn;

/// The `operator` and `resolver` settings
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OperatorConfig {
    /// Operator JWTs, or files holding them
    pub operators: Vec<String>,
    pub resolver: Resolver,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Resolver {
    /// `resolver: MEMORY` with the account JWTs of `resolver_preload`
    Memory(Vec<(String, String)>),
    /// `<account>.jwt` files in a directory, read at start
    Directory(Utf8PathBuf),
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum JwtError {
    #[error("not a JWT")]
    Format,
    #[error("unsupported JWT algorithm {0}")]
    Algorithm(String),
    #[error("invalid JWT claims: {0}")]
    Claims(String),
    #[error("invalid JWT issuer: {0}")]
    Issuer(String),
    #[error("invalid JWT signature")]
    Signature,
    #[error("the JWT has expired")]
    Expired,
    #[error("the JWT is not valid yet")]
    NotYetValid,
}

#[derive(Deserialize)]
struct Header {
    alg: String,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Claims<T> {
    #[serde(default)]
    pub iat: i64,
    #[serde(default)]
    pub exp: i64,
    #[serde(default)]
    pub nbf: i64,
    pub iss: String,
    pub sub: String,
    pub nats: T,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct OperatorClaims {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    signing_keys: Vec<String>,
    #[serde(default)]
    system_account: String,
    /// Only the signing keys may sign, for the operator and its accounts, and
    /// not their own keys
    #[serde(default)]
    strict_signing_key_usage: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct AccountClaims {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    imports: Vec<JwtImport>,
    #[serde(default)]
    exports: Vec<JwtExport>,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    signing_keys: Vec<SigningKey>,
    #[serde(default)]
    revocations: HashMap<String, i64>,
    #[serde(default)]
    strict_signing_key_usage: bool,
    #[serde(default)]
    default_permissions: JwtPermissions,
    #[serde(default)]
    authorization: ExternalAuthorization,
}

/// The account's auth callout: a service decides about all users but these
#[derive(Debug, Clone, Default, Deserialize)]
struct ExternalAuthorization {
    #[serde(default)]
    auth_users: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct Limits {
    #[serde(default)]
    mem_storage: i64,
    #[serde(default)]
    disk_storage: i64,
    #[serde(default)]
    disallow_bearer: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct JwtImport {
    #[serde(default)]
    subject: String,
    #[serde(default)]
    account: String,
    #[serde(default)]
    token: String,
    #[serde(default)]
    to: String,
    #[serde(default)]
    local_subject: String,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Debug, Clone, Deserialize)]
struct JwtExport {
    #[serde(default)]
    subject: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    token_req: bool,
    #[serde(default)]
    account_token_position: u64,
    #[serde(default)]
    response_type: String,
    /// Nanoseconds
    #[serde(default)]
    response_threshold: u64,
}

/// A key, or a scoped key whose users get the limits of its template
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum SigningKey {
    Key(String),
    Scoped {
        key: String,
        #[serde(default)]
        template: JwtPermissions,
    },
}

/// What a user may do, by the user's JWT, or by the template of a scoped key or
/// the default permissions of the account
#[derive(Debug, Clone, Default, Deserialize)]
struct JwtPermissions {
    #[serde(rename = "pub", default)]
    publish: JwtRules,
    #[serde(rename = "sub", default)]
    subscribe: JwtRules,
    #[serde(default)]
    resp: Option<JwtResponses>,
    #[serde(default)]
    bearer_token: bool,
    // Not supported, so users with one of these are refused
    #[serde(default)]
    src: Vec<String>,
    #[serde(default)]
    times: Vec<serde::de::IgnoredAny>,
    #[serde(default)]
    allowed_connection_types: Vec<String>,
    #[serde(default)]
    proxy_required: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct JwtRules {
    #[serde(default)]
    allow: Vec<String>,
    #[serde(default)]
    deny: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct JwtResponses {
    #[serde(default)]
    max: i64,
    /// Nanoseconds
    #[serde(default)]
    ttl: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct UserClaims {
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(flatten)]
    permissions: JwtPermissions,
    #[serde(default)]
    issuer_account: String,
}

/// The period a JWT is valid in, in seconds since 1970; 0 means no limit
#[derive(Debug, Clone, Copy)]
struct Validity {
    exp: i64,
    nbf: i64,
}

impl Validity {
    fn check(&self) -> Result<(), JwtError> {
        let now = now();
        if self.exp > 0 && self.exp <= now {
            return Err(JwtError::Expired);
        }
        if self.nbf > 0 && self.nbf > now {
            return Err(JwtError::NotYetValid);
        }
        Ok(())
    }
}

impl<T> Claims<T> {
    fn validity(&self) -> Validity {
        Validity {
            exp: self.exp,
            nbf: self.nbf,
        }
    }
}

/// Decodes a JWT and checks its signature by its issuer, which must be a
/// key of one of `issuers`; its [Validity] is left to the caller
pub(crate) fn decode<T: serde::de::DeserializeOwned>(
    token: &str,
    issuers: &[KeyKind],
) -> Result<(Claims<T>, PublicKey), JwtError> {
    let token = token.trim();
    let mut parts = token.split('.');
    let (Some(header), Some(claims), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(JwtError::Format);
    };
    let b64 = |s: &str| BASE64_URL_SAFE_NO_PAD.decode(s.trim_end_matches('='));
    let header: Header = b64(header)
        .ok()
        .and_then(|h| serde_json::from_slice(&h).ok())
        .ok_or(JwtError::Format)?;
    if header.alg != "ed25519-nkey" && header.alg != "ed25519" {
        return Err(JwtError::Algorithm(header.alg));
    }
    let payload = b64(claims).map_err(|_| JwtError::Format)?;
    let claims: Claims<T> =
        serde_json::from_slice(&payload).map_err(|e| JwtError::Claims(e.to_string()))?;
    let issuer = issuers
        .iter()
        .find_map(|kind| PublicKey::decode(&claims.iss, *kind).ok())
        .ok_or_else(|| JwtError::Issuer(claims.iss.clone()))?;
    let signature = b64(signature).map_err(|_| JwtError::Format)?;
    let signed = &token[..token.rfind('.').unwrap_or_default()];
    if !issuer.verify(signed.as_bytes(), &signature) {
        return Err(JwtError::Signature);
    }
    Ok((claims, issuer))
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// A JWT given in the configuration, or a file holding one
fn read_jwt(value: &str) -> anyhow::Result<String> {
    if value.trim_start().starts_with("eyJ") {
        return Ok(value.trim().to_string());
    }
    let text = std::fs::read_to_string(value).with_context(|| format!("Cannot read {value}"))?;
    // A creds-style file: the JWT between BEGIN and END lines
    let jwt = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("eyJ"))
        .with_context(|| format!("No JWT in {value}"))?;
    Ok(jwt.to_string())
}

/// The trusted operators and their accounts
pub(crate) struct Operator {
    /// Keys that may sign account JWTs, and whether the operator is strict: its
    /// accounts may sign user JWTs only with their signing keys
    keys: Vec<(PublicKey, bool)>,
    accounts: HashMap<String, TrustedAccount>,
    pub system_account: Option<String>,
}

struct TrustedAccount {
    /// Keys that may sign user JWTs: the account's own key and its signing
    /// keys, with the templates of scoped keys
    keys: Vec<(PublicKey, Option<JwtPermissions>)>,
    claims: AccountClaims,
    /// Checked at each login: the broker may start before the clock is set
    validity: Validity,
}

/// Who a user JWT lets in
#[derive(Debug)]
pub(crate) struct JwtLogin {
    /// The user's public key
    pub user: String,
    pub account: String,
    pub permissions: Permissions,
    /// When the JWT of the user or the account expires, in seconds since 1970
    pub expires: Option<i64>,
}

impl Operator {
    /// Reads the operators and the accounts of the resolver; returns the
    /// accounts as if they were configured in an `accounts` block
    pub fn load(config: &OperatorConfig) -> anyhow::Result<(Operator, Vec<AccountConfig>)> {
        let mut keys = Vec::new();
        let mut system_account = None;
        for value in &config.operators {
            let jwt = read_jwt(value)?;
            let (claims, issuer) = decode::<OperatorClaims>(&jwt, &[KeyKind::Operator])
                .with_context(|| format!("Invalid operator JWT {value}"))?;
            claims
                .validity()
                .check()
                .with_context(|| format!("Invalid operator JWT {value}"))?;
            anyhow::ensure!(
                claims.nats.kind == "operator",
                "{value} is not an operator JWT"
            );
            anyhow::ensure!(
                claims.sub == claims.iss,
                "The operator JWT {value} is not self-signed"
            );
            let strict = claims.nats.strict_signing_key_usage;
            if !strict {
                keys.push((issuer, strict));
            }
            for key in &claims.nats.signing_keys {
                let key = PublicKey::decode(key, KeyKind::Operator)
                    .with_context(|| format!("Invalid operator signing key {key}"))?;
                keys.push((key, strict));
            }
            if !claims.nats.system_account.is_empty() {
                system_account = Some(claims.nats.system_account.clone());
            }
        }
        anyhow::ensure!(
            !keys.is_empty(),
            "No operator JWT with a key to sign accounts"
        );

        let jwts = match &config.resolver {
            Resolver::Memory(preload) => preload.clone(),
            Resolver::Directory(dir) => read_directory(dir)?,
        };
        let mut operator = Operator {
            keys,
            accounts: HashMap::new(),
            system_account,
        };
        let mut configs = Vec::new();
        for (name, jwt) in jwts {
            let (claims, issuer) = decode::<AccountClaims>(&jwt, &[KeyKind::Operator])
                .with_context(|| format!("Invalid account JWT for {name}"))?;
            let validity = claims.validity();
            if let Err(e) = validity.check() {
                warn!("Users of account {name} cannot connect for now: {e}");
            }
            let (_, strict) = operator
                .keys
                .iter()
                .find(|(key, _)| *key == issuer)
                .with_context(|| {
                    format!("The JWT of account {name} is not signed by a trusted operator")
                })?;
            anyhow::ensure!(
                claims.nats.kind == "account" && claims.sub == name,
                "The JWT given for account {name} is not the JWT of that account"
            );
            let account_key = PublicKey::decode(&claims.sub, KeyKind::Account)
                .with_context(|| format!("Invalid account key {name}"))?;
            let mut keys = Vec::new();
            if !strict && !claims.nats.strict_signing_key_usage {
                keys.push((account_key, None));
            }
            for key in &claims.nats.signing_keys {
                let (key, template) = match key {
                    SigningKey::Key(key) => (key, None),
                    SigningKey::Scoped { key, template } => (key, Some(template.clone())),
                };
                keys.push((
                    PublicKey::decode(key, KeyKind::Account)
                        .with_context(|| format!("Invalid signing key {key} of account {name}"))?,
                    template,
                ));
            }
            configs.push(account_config(&name, &claims)?);
            operator.accounts.insert(
                name.clone(),
                TrustedAccount {
                    keys,
                    claims: claims.nats,
                    validity,
                },
            );
        }
        Ok((operator, configs))
    }

    /// Checks a user JWT and the signature of the nonce
    pub fn authenticate(
        &self,
        jwt: &str,
        nonce: Option<&str>,
        signature: Option<&str>,
    ) -> anyhow::Result<JwtLogin> {
        let (claims, issuer) = decode::<UserClaims>(jwt, &[KeyKind::Account])?;
        claims.validity().check()?;
        anyhow::ensure!(claims.nats.kind == "user", "not a user JWT");
        let account_name = if claims.nats.issuer_account.is_empty() {
            &claims.iss
        } else {
            &claims.nats.issuer_account
        };
        let account = self
            .accounts
            .get(account_name)
            .with_context(|| format!("unknown account {account_name}"))?;
        let validity = account.validity;
        validity.check().context("the account")?;
        let (_, scope) = account
            .keys
            .iter()
            .find(|(key, _)| *key == issuer)
            .with_context(|| format!("{} is not a signing key of {account_name}", claims.iss))?;
        let user = PublicKey::decode(&claims.sub, KeyKind::User).context("invalid user key")?;
        let revoked = |key: &str| {
            account
                .claims
                .revocations
                .get(key)
                .is_some_and(|at| *at >= claims.iat)
        };
        anyhow::ensure!(
            !revoked(&claims.sub) && !revoked("*"),
            "the user is revoked"
        );
        // As nats-server
        let own = &claims.nats.permissions;
        anyhow::ensure!(
            scope.is_none() || (own.is_empty() && !own.bearer_token && !own.is_restricted()),
            "users of a scoped signing key can not have permissions of their own"
        );
        let granted = scope.as_ref().unwrap_or(own);
        let auth_users = &account.claims.authorization.auth_users;
        anyhow::ensure!(
            auth_users.is_empty() || auth_users.contains(&claims.sub),
            "the auth callout of the account is not supported"
        );
        if granted.bearer_token {
            anyhow::ensure!(
                !account.claims.limits.disallow_bearer,
                "the account does not allow bearer tokens"
            );
        } else {
            let (Some(nonce), Some(signature)) = (nonce, signature) else {
                anyhow::bail!("no signature of the nonce");
            };
            anyhow::ensure!(
                user.verify_encoded(nonce.as_bytes(), signature),
                "invalid signature of the nonce"
            );
        }
        let permissions = if granted.is_empty() {
            account.claims.default_permissions.to_permissions()
        } else {
            granted.to_permissions()
        };
        // Letting the user in without these would allow more than the JWT does
        anyhow::ensure!(
            !granted.is_restricted(),
            "restrictions by address, time, connection type or proxy are not supported"
        );
        let (publish, subscribe) = (&permissions.publish, &permissions.subscribe);
        let unsupported = [publish, subscribe]
            .into_iter()
            .flat_map(|r| r.allow.iter().flatten().chain(&r.deny))
            .find(|s| s.contains(char::is_whitespace) || s.contains("{{"));
        if let Some(subject) = unsupported {
            anyhow::bail!(
                "permissions for a queue group or with a template are not supported: {subject:?}"
            );
        }
        Ok(JwtLogin {
            account: account_name.clone(),
            expires: [claims.exp, validity.exp]
                .into_iter()
                .filter(|exp| *exp > 0)
                .min(),
            user: claims.sub,
            permissions,
        })
    }
}

/// `<account public key>.jwt` files
fn read_directory(dir: &Utf8PathBuf) -> anyhow::Result<Vec<(String, String)>> {
    let mut jwts = Vec::new();
    let entries = dir
        .read_dir_utf8()
        .with_context(|| format!("Cannot read the resolver directory {dir}"))?;
    for entry in entries {
        let path = entry?.into_path();
        let Some(name) = path.file_name().and_then(|n| n.strip_suffix(".jwt")) else {
            continue;
        };
        let jwt = std::fs::read_to_string(&path).with_context(|| format!("Cannot read {path}"))?;
        jwts.push((name.to_string(), jwt.trim().to_string()));
    }
    jwts.sort();
    Ok(jwts)
}

/// An account JWT as an `accounts` entry
fn account_config(name: &str, claims: &Claims<AccountClaims>) -> anyhow::Result<AccountConfig> {
    let nats = &claims.nats;
    let mut exports = Vec::new();
    for export in &nats.exports {
        anyhow::ensure!(
            !export.token_req,
            "Account {name} exports {} to accounts with activation tokens, which tedge-broker does not support",
            export.subject
        );
        anyhow::ensure!(
            export.account_token_position == 0,
            "Account {name} exports {} with an account token position, which tedge-broker does not support",
            export.subject
        );
        exports.push(ExportConfig {
            kind: export_kind(&export.kind)?,
            subject: export.subject.clone(),
            accounts: None,
            response_type: match export.response_type.as_str() {
                "Stream" | "Chunked" => ResponseType::Stream,
                _ => ResponseType::Singleton,
            },
            response_threshold: match export.response_threshold {
                0 => DEFAULT_RESPONSE_THRESHOLD,
                ns => Duration::from_nanos(ns),
            },
        });
    }
    let mut imports = Vec::new();
    for import in &nats.imports {
        anyhow::ensure!(
            import.token.is_empty(),
            "Account {name} imports {} with an activation token, which tedge-broker does not support",
            import.subject
        );
        anyhow::ensure!(
            !import.local_subject.contains('$'),
            "Account {name} imports {} as {}: $N references are not supported",
            import.subject,
            import.local_subject
        );
        let kind = export_kind(&import.kind)?;
        let local = (!import.local_subject.is_empty()).then(|| import.local_subject.clone());
        let (subject, to) = match kind {
            // `to` is a prefix for streams
            ExportKind::Stream => (
                import.subject.clone(),
                local.or_else(|| {
                    (!import.to.is_empty()).then(|| format!("{}.{}", import.to, import.subject))
                }),
            ),
            // and the exporter's subject for services, as nats-server reads it
            ExportKind::Service => match local {
                Some(local) => (import.subject.clone(), Some(local)),
                None if !import.to.is_empty() => (import.to.clone(), Some(import.subject.clone())),
                None => (import.subject.clone(), None),
            },
        };
        imports.push(ImportConfig {
            kind,
            account: import.account.clone(),
            subject,
            to,
        });
    }
    Ok(AccountConfig {
        name: name.to_string(),
        users: Vec::new(),
        exports,
        imports,
        jetstream: nats.limits.mem_storage != 0 || nats.limits.disk_storage != 0,
    })
}

fn export_kind(kind: &str) -> anyhow::Result<ExportKind> {
    match kind {
        "stream" | "" => Ok(ExportKind::Stream),
        "service" => Ok(ExportKind::Service),
        _ => anyhow::bail!("Unknown export type {kind}"),
    }
}

impl JwtPermissions {
    /// Whether there are restrictions that the broker does not enforce
    fn is_restricted(&self) -> bool {
        !self.src.is_empty()
            || !self.times.is_empty()
            || !self.allowed_connection_types.is_empty()
            || self.proxy_required
    }

    /// Whether there are no permissions, so that the default ones apply
    fn is_empty(&self) -> bool {
        self.publish.allow.is_empty()
            && self.publish.deny.is_empty()
            && self.subscribe.allow.is_empty()
            && self.subscribe.deny.is_empty()
            && self.resp.is_none()
    }

    fn to_permissions(&self) -> Permissions {
        let rules = |r: &JwtRules| Rules {
            allow: (!r.allow.is_empty()).then(|| r.allow.clone()),
            deny: r.deny.clone(),
        };
        let mut permissions = Permissions {
            publish: rules(&self.publish),
            subscribe: rules(&self.subscribe),
            responses: self.resp.as_ref().map(|r| ResponsePermission {
                max: r.max,
                expires: Duration::from_nanos(r.ttl),
            }),
        };
        // As for allow_responses in the configuration file
        if permissions.responses.is_some() && permissions.publish.allow.is_none() {
            permissions.publish.allow = Some(Vec::new());
        }
        permissions
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ring::signature::Ed25519KeyPair;
    use ring::signature::KeyPair;
    use serde_json::json;

    /// An nkey key pair, to sign JWTs in tests
    pub(crate) struct Key {
        pair: Ed25519KeyPair,
        pub public: String,
    }

    impl Key {
        pub fn new(kind: KeyKind) -> Key {
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
            let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
            let public = PublicKey::from_raw(kind, pair.public_key().as_ref()).encode();
            Key { pair, public }
        }

        pub fn sign(&self, data: &[u8]) -> String {
            BASE64_URL_SAFE_NO_PAD.encode(self.pair.sign(data).as_ref())
        }

        /// A JWT for `sub` with the `nats` claims, signed by this key
        pub fn jwt(&self, sub: &str, nats: serde_json::Value, extra: serde_json::Value) -> String {
            let header = BASE64_URL_SAFE_NO_PAD.encode(br#"{"typ":"JWT","alg":"ed25519-nkey"}"#);
            let mut claims = json!({"iss": self.public, "sub": sub, "iat": now(), "nats": nats});
            if let (Some(c), Some(e)) = (claims.as_object_mut(), extra.as_object()) {
                c.extend(e.clone());
            }
            let claims = BASE64_URL_SAFE_NO_PAD.encode(claims.to_string());
            let signed = format!("{header}.{claims}");
            let sig = self.sign(signed.as_bytes());
            format!("{signed}.{sig}")
        }
    }

    struct Setup {
        operator: Operator,
        account: Key,
        user: Key,
    }

    fn setup(account_nats: serde_json::Value) -> Setup {
        setup_with(account_nats, json!({}))
    }

    fn setup_with(account_nats: serde_json::Value, account_extra: serde_json::Value) -> Setup {
        let op = Key::new(KeyKind::Operator);
        let op_jwt = op.jwt(
            &op.public,
            json!({"type": "operator", "version": 2}),
            json!({}),
        );
        let account = Key::new(KeyKind::Account);
        let acc_jwt = op.jwt(&account.public, account_nats, account_extra);
        let config = OperatorConfig {
            operators: vec![op_jwt],
            resolver: Resolver::Memory(vec![(account.public.clone(), acc_jwt)]),
        };
        let (operator, accounts) = Operator::load(&config).unwrap();
        assert_eq!(accounts.len(), 1);
        Setup {
            operator,
            account,
            user: Key::new(KeyKind::User),
        }
    }

    /// An account with default permissions and a scoped key with `template`
    fn setup_scoped(template: serde_json::Value) -> (Setup, Key) {
        let scoped = Key::new(KeyKind::Account);
        let s = setup(json!({
            "type": "account",
            "default_permissions": {"sub": {"allow": ["default"]}},
            "signing_keys": [
                {"kind": "user_scope", "key": scoped.public, "role": "r", "template": template}
            ]
        }));
        (s, scoped)
    }

    impl Setup {
        /// A user JWT signed by `scoped`, with the claims `own`
        fn scoped_jwt(&self, scoped: &Key, mut own: serde_json::Value) -> String {
            own["type"] = json!("user");
            own["issuer_account"] = json!(self.account.public);
            scoped.jwt(&self.user.public, own, json!({}))
        }
    }

    #[test]
    fn authenticates_a_user_signed_by_its_account() {
        let s = setup(json!({"type": "account", "version": 2}));
        let jwt = s.account.jwt(
            &s.user.public,
            json!({"type": "user", "version": 2, "pub": {"allow": ["te.>"]}, "sub": {"deny": ["x"]}}),
            json!({}),
        );
        let nonce = "abcdefghijklmno";
        let sig = s.user.sign(nonce.as_bytes());
        let login = s
            .operator
            .authenticate(&jwt, Some(nonce), Some(&sig))
            .unwrap();
        assert_eq!(login.user, s.user.public);
        assert_eq!(login.account, s.account.public);
        assert_eq!(login.expires, None);
        let permissions = login.permissions;
        assert_eq!(permissions.publish.allow, Some(vec!["te.>".to_string()]));
        assert_eq!(permissions.subscribe.allow, None);
        assert_eq!(permissions.subscribe.deny, vec!["x".to_string()]);

        let other = Key::new(KeyKind::User);
        let bad_sig = other.sign(nonce.as_bytes());
        assert!(s
            .operator
            .authenticate(&jwt, Some(nonce), Some(&bad_sig))
            .is_err());
        assert!(s.operator.authenticate(&jwt, Some(nonce), None).is_err());
        // Signed by an unknown account
        let stranger = Key::new(KeyKind::Account);
        let jwt = stranger.jwt(&s.user.public, json!({"type": "user"}), json!({}));
        assert!(s
            .operator
            .authenticate(&jwt, Some(nonce), Some(&sig))
            .is_err());
    }

    #[test]
    fn rejects_expired_tampered_and_revoked_jwts() {
        let user = Key::new(KeyKind::User);
        let s = setup(json!({"type": "account", "revocations": {user.public.clone(): now() + 10}}));
        let nonce = "n";
        let jwt = s
            .account
            .jwt(&user.public, json!({"type": "user"}), json!({}));
        let err = s
            .operator
            .authenticate(&jwt, Some(nonce), Some(&user.sign(b"n")))
            .unwrap_err();
        assert!(err.to_string().contains("revoked"), "{err}");

        let u = &s.user;
        let expired = s.account.jwt(
            &u.public,
            json!({"type": "user"}),
            json!({"exp": now() - 1}),
        );
        let err = s
            .operator
            .authenticate(&expired, Some(nonce), Some(&u.sign(b"n")))
            .unwrap_err();
        assert_eq!(err.downcast_ref(), Some(&JwtError::Expired));

        let jwt = s.account.jwt(&u.public, json!({"type": "user"}), json!({}));
        let mut parts: Vec<String> = jwt.split('.').map(str::to_string).collect();
        parts[1] = BASE64_URL_SAFE_NO_PAD.encode(
            json!({"iss": s.account.public, "sub": u.public, "nats": {"type": "user", "pub": {"allow": [">"]}}})
                .to_string(),
        );
        let err = s
            .operator
            .authenticate(&parts.join("."), Some(nonce), Some(&u.sign(b"n")))
            .unwrap_err();
        assert_eq!(err.downcast_ref(), Some(&JwtError::Signature));
    }

    #[test]
    fn an_expired_account_keeps_only_its_own_users_out() {
        let bearer = json!({"type": "user", "bearer_token": true});
        for (extra, want) in [
            (json!({"exp": now() - 1}), JwtError::Expired),
            (json!({"nbf": now() + 1000}), JwtError::NotYetValid),
        ] {
            // Loads, as setup_with checks
            let s = setup_with(json!({"type": "account"}), extra);
            let jwt = s.account.jwt(&s.user.public, bearer.clone(), json!({}));
            let err = s.operator.authenticate(&jwt, None, None).unwrap_err();
            assert_eq!(err.downcast_ref(), Some(&want));
        }

        // The earlier of the two ends the login
        let soon = now() + 100;
        for (account, user) in [(soon, soon + 100), (soon + 100, soon), (soon, 0), (0, soon)] {
            let s = setup_with(json!({"type": "account"}), json!({"exp": account}));
            let jwt = s
                .account
                .jwt(&s.user.public, bearer.clone(), json!({"exp": user}));
            let login = s.operator.authenticate(&jwt, None, None).unwrap();
            assert_eq!(login.expires, Some(soon));
        }
    }

    #[test]
    fn refuses_users_with_restrictions_that_are_not_supported() {
        for restriction in [
            json!({"src": ["10.0.0.0/8"]}),
            json!({"times": [{"start": "08:00:00", "end": "17:00:00"}]}),
            json!({"allowed_connection_types": ["WEBSOCKET"]}),
            json!({"proxy_required": true}),
            json!({"sub": {"allow": ["a"], "deny": ["foo q"]}}),
            json!({"pub": {"allow": ["a.>"], "deny": ["a.{{name()}}"]}}),
        ] {
            let mut claims = json!({"bearer_token": true});
            claims
                .as_object_mut()
                .unwrap()
                .extend(restriction.as_object().unwrap().clone());

            // Those of the user
            let s = setup(json!({"type": "account"}));
            let mut user = claims.clone();
            user["type"] = json!("user");
            let jwt = s.account.jwt(&s.user.public, user, json!({}));
            let err = s.operator.authenticate(&jwt, None, None).unwrap_err();
            assert!(err.to_string().contains("not supported"), "{err}");

            // And those that the user has from a scoped key
            let (s, scoped) = setup_scoped(claims);
            let jwt = s.scoped_jwt(&scoped, json!({}));
            let err = s.operator.authenticate(&jwt, None, None).unwrap_err();
            assert!(err.to_string().contains("not supported"), "{err}");
        }
    }

    #[test]
    fn signing_keys_and_bearer_tokens() {
        let signer = Key::new(KeyKind::Account);
        let s = setup(json!({"type": "account", "signing_keys": [signer.public]}));
        let issuer = s.account.public.clone();
        let jwt = signer.jwt(
            &s.user.public,
            json!({"type": "user", "issuer_account": issuer, "bearer_token": true}),
            json!({}),
        );
        let login = s.operator.authenticate(&jwt, None, None).unwrap();
        assert_eq!(login.account, issuer);
        assert_eq!(login.permissions, Permissions::default());
    }

    #[test]
    fn users_of_a_scoped_key_have_what_its_template_says() {
        let only = json!({"sub": {"allow": ["only.>"]}});
        let (s, scoped) = setup_scoped(only.clone());
        let jwt = s.scoped_jwt(&scoped, json!({}));
        assert!(s.operator.authenticate(&jwt, None, None).is_err());
        let sig = s.user.sign(b"n");
        let login = s.operator.authenticate(&jwt, Some("n"), Some(&sig));
        assert_eq!(
            login.unwrap().permissions.subscribe.allow,
            Some(vec!["only.>".to_string()])
        );

        // As nats-server, users who claim anything for themselves are refused
        for own in [
            json!({"sub": {"allow": [">"]}}),
            json!({"bearer_token": true}),
            json!({"src": ["10.0.0.0/8"]}),
        ] {
            let jwt = s.scoped_jwt(&scoped, own);
            let login = s.operator.authenticate(&jwt, Some("n"), Some(&sig));
            let err = login.unwrap_err().to_string();
            assert!(err.contains("scoped"), "{err}");
        }

        // The template can make them bearers, unless the account forbids it
        let bearer = json!({"bearer_token": true});
        let (s, scoped) = setup_scoped(bearer.clone());
        let jwt = s.scoped_jwt(&scoped, json!({}));
        let login = s.operator.authenticate(&jwt, None, None).unwrap();
        // And it has no permissions, so those of the account apply
        assert_eq!(
            login.permissions.subscribe.allow,
            Some(vec!["default".to_string()])
        );
        let scoped = Key::new(KeyKind::Account);
        let s = setup(json!({
            "type": "account",
            "limits": {"disallow_bearer": true},
            "signing_keys": [{"kind": "user_scope", "key": scoped.public, "template": bearer}]
        }));
        let jwt = s.scoped_jwt(&scoped, json!({}));
        let err = s.operator.authenticate(&jwt, None, None).unwrap_err();
        assert!(err.to_string().contains("bearer"), "{err}");
    }

    #[test]
    fn only_signing_keys_sign_when_the_operator_or_the_account_asks_for_it() {
        let op = Key::new(KeyKind::Operator);
        let op_signer = Key::new(KeyKind::Operator);
        let account = Key::new(KeyKind::Account);
        let signer = Key::new(KeyKind::Account);
        let user = Key::new(KeyKind::User);
        let load = |strict: bool, issuer: &Key, strict_account: bool| {
            Operator::load(&OperatorConfig {
                operators: vec![op.jwt(
                    &op.public,
                    json!({"type": "operator", "signing_keys": [op_signer.public], "strict_signing_key_usage": strict}),
                    json!({}),
                )],
                resolver: Resolver::Memory(vec![(
                    account.public.clone(),
                    issuer.jwt(
                        &account.public,
                        json!({"type": "account", "signing_keys": [signer.public], "strict_signing_key_usage": strict_account}),
                        json!({}),
                    ),
                )]),
            })
            .map(|(operator, _)| operator)
        };
        let may_sign = |operator: &Operator| {
            [&account, &signer].map(|key| {
                let claims =
                    json!({"type": "user", "issuer_account": account.public, "bearer_token": true});
                let jwt = key.jwt(&user.public, claims, json!({}));
                operator.authenticate(&jwt, None, None).is_ok()
            })
        };
        assert_eq!(may_sign(&load(false, &op, false).unwrap()), [true, true]);
        assert_eq!(may_sign(&load(false, &op, true).unwrap()), [false, true]);
        assert_eq!(
            may_sign(&load(true, &op_signer, false).unwrap()),
            [false, true]
        );
        assert!(load(true, &op, false).is_err());
    }

    #[test]
    fn users_that_need_an_auth_callout_are_refused() {
        let service = Key::new(KeyKind::User);
        let s = setup(json!({
            "type": "account", "authorization": {"auth_users": [service.public]}
        }));
        let login = |user: &Key| {
            let claims = json!({"type": "user", "bearer_token": true});
            let jwt = s.account.jwt(&user.public, claims, json!({}));
            s.operator.authenticate(&jwt, None, None)
        };
        assert!(login(&service).is_ok());
        let err = login(&s.user).unwrap_err().to_string();
        assert!(err.contains("callout"), "{err}");
    }

    #[test]
    fn refuses_exports_that_are_limited_in_ways_not_supported() {
        for limit in [
            json!({"token_req": true}),
            json!({"account_token_position": 2}),
        ] {
            let mut export = json!({"subject": "svc.*", "type": "service"});
            export
                .as_object_mut()
                .unwrap()
                .extend(limit.as_object().unwrap().clone());
            let claims: Claims<AccountClaims> = serde_json::from_value(json!({
                "iss": "O", "sub": "A", "nats": {"type": "account", "exports": [export]}
            }))
            .unwrap();
            assert!(account_config("A", &claims).is_err(), "{limit}");
        }
    }

    #[test]
    fn reads_exports_imports_and_jetstream_from_account_jwts() {
        let op = Key::new(KeyKind::Operator);
        let claims: Claims<AccountClaims> = serde_json::from_value(json!({
            "iss": op.public, "sub": "A",
            "nats": {
                "type": "account",
                "limits": {"disk_storage": -1},
                "exports": [{"subject": "svc", "type": "service", "response_type": "Stream", "response_threshold": 5_000_000_000u64}],
                "imports": [
                    {"subject": "e.>", "account": "B", "to": "p", "type": "stream"},
                    {"subject": "q", "account": "B", "local_subject": "local.q", "type": "service"},
                    {"subject": "r", "account": "B", "to": "remote.r", "type": "service"},
                ]
            }
        }))
        .unwrap();
        let config = account_config("A", &claims).unwrap();
        assert!(config.jetstream);
        assert_eq!(config.exports[0].kind, ExportKind::Service);
        assert_eq!(config.exports[0].response_type, ResponseType::Stream);
        assert_eq!(config.exports[0].response_threshold, Duration::from_secs(5));
        let imports: Vec<_> = config
            .imports
            .iter()
            .map(|i| (i.subject.as_str(), i.to.as_deref()))
            .collect();
        assert_eq!(
            imports,
            vec![
                ("e.>", Some("p.e.>")),
                ("q", Some("local.q")),
                ("remote.r", Some("r")),
            ]
        );
    }

    #[test]
    fn rejects_accounts_not_signed_by_the_operator() {
        let op = Key::new(KeyKind::Operator);
        let rogue = Key::new(KeyKind::Operator);
        let account = Key::new(KeyKind::Account);
        let config = OperatorConfig {
            operators: vec![op.jwt(&op.public, json!({"type": "operator"}), json!({}))],
            resolver: Resolver::Memory(vec![(
                account.public.clone(),
                rogue.jwt(&account.public, json!({"type": "account"}), json!({})),
            )]),
        };
        let err = Operator::load(&config).err().unwrap();
        assert!(err.to_string().contains("not signed"), "{err}");
    }
}
