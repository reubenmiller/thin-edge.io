//! Accounts: separate subject namespaces in one broker
//!
//! Every client belongs to one account and only exchanges messages with
//! clients of the same account, except through exports and imports:
//!
//! - a stream export lets other accounts import the messages published on
//!   its subjects, optionally under another subject (`prefix`, `to`)
//! - a service export lets other accounts send requests to it; the request's
//!   reply subject is replaced by a `_R_.` subject of the exporting account,
//!   and responses to it are forwarded to the requester
//!
//! Without an `accounts` block every client is in the global account, `$G`.
//! JetStream serves one account: `$G` without accounts, otherwise the account
//! with `jetstream: enabled`. MQTT clients use that account (or `$G`).

use crate::auth::config::AccountConfig;
use crate::auth::config::ExportKind;
use crate::auth::config::ResponseType;
use crate::auth::jwt::Operator;
use crate::config::BrokerConfig;
use crate::config::UserConfig;
use crate::jetstream::api::subject_matches;
use crate::security::covers;
use crate::server::Subscription;
use crate::sublist::Sublist;
use anyhow::Context;
use bytes::Bytes;
use portable_atomic::AtomicU64;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::RwLockWriteGuard;
use std::time::Duration;
use std::time::Instant;

pub(crate) const GLOBAL_ACCOUNT: &str = "$G";
pub(crate) const SYSTEM_ACCOUNT: &str = "$SYS";

/// Prefix of the reply subjects of requests to imported services
const RESPONSE_PREFIX: &[u8] = b"_R_.";

/// Pending responses an account keeps before looking for expired ones
const RESPONSE_SWEEP_ABOVE: usize = 256;

pub(crate) struct Accounts {
    list: Vec<Arc<Account>>,
    /// The users of each configured account
    users: Vec<(Arc<Account>, Vec<UserConfig>)>,
    /// The account JetStream serves, if any
    jetstream: Option<usize>,
    /// In operator mode, the trusted operators and accounts
    operator: Option<Operator>,
}

pub(crate) struct Account {
    pub index: usize,
    pub name: String,
    pub subs: RwLock<Sublist<Subscription>>,
    /// Changes with every change to `subs`, so that lookups can be reused
    /// while it stays the same
    pub generation: AtomicU64,
    /// Stream exports of this account that other accounts import
    pub stream_routes: Vec<Route>,
    /// Services this account imports
    pub service_imports: Vec<Route>,
    /// Reply subjects of requests sent to this account's services, and where
    /// the responses go
    responses: Mutex<PendingResponses>,
}

#[derive(Default)]
struct PendingResponses {
    by_subject: HashMap<Bytes, PendingResponse>,
    /// How many there are when the expired ones are next looked for
    sweep_at: usize,
}

/// Messages on `from` (a subject pattern in this account) go to account
/// `to_account`, on the same subject or mapped to `to`
pub(crate) struct Route {
    pub from: Bytes,
    pub to_account: usize,
    pub to: Option<Bytes>,
    pub response_type: ResponseType,
    pub response_threshold: Duration,
}

struct PendingResponse {
    to_account: usize,
    reply: Bytes,
    response_type: ResponseType,
    deadline: Instant,
}

/// The accounts to create, from the `accounts` block or from JWTs
struct AccountsConfig {
    accounts: Vec<AccountConfig>,
    system_account: Option<String>,
}

impl Accounts {
    /// The global account alone, without users
    pub fn single() -> Arc<Accounts> {
        Arc::new(Accounts {
            list: vec![Arc::new(Account::new(0, GLOBAL_ACCOUNT))],
            users: Vec::new(),
            jetstream: Some(0),
            operator: None,
        })
    }

    pub fn new(config: &BrokerConfig) -> anyhow::Result<Arc<Accounts>> {
        let (operator, account_configs, system_account) = match &config.operator {
            Some(operator) => {
                let (operator, accounts) =
                    Operator::load(operator).context("Invalid operator configuration")?;
                let system = config
                    .system_account
                    .clone()
                    .or_else(|| operator.system_account.clone());
                (Some(operator), accounts, system)
            }
            None => (None, config.accounts.clone(), config.system_account.clone()),
        };
        if account_configs.is_empty() && operator.is_none() {
            return Ok(Accounts::single());
        }
        let config = AccountsConfig {
            accounts: account_configs,
            system_account,
        };
        let mut names: Vec<&str> = vec![GLOBAL_ACCOUNT];
        for account in &config.accounts {
            anyhow::ensure!(
                account.name != GLOBAL_ACCOUNT,
                "{GLOBAL_ACCOUNT} is a reserved account name"
            );
            names.push(&account.name);
        }
        let system = config.system_account.as_deref().unwrap_or(SYSTEM_ACCOUNT);
        if !names.contains(&system) {
            anyhow::ensure!(
                config.system_account.is_none() || operator.is_some(),
                "system_account {system} is not a configured account"
            );
            names.push(system);
        }
        let index_of = |name: &str| names.iter().position(|n| *n == name);

        let mut accounts: Vec<Account> = names
            .iter()
            .enumerate()
            .map(|(i, name)| Account::new(i, name))
            .collect();
        let mut jetstream = None;
        for account in &config.accounts {
            let importer = index_of(&account.name).expect("listed above");
            if account.jetstream {
                if let Some(other) = jetstream {
                    anyhow::bail!(
                        "JetStream is enabled for accounts {} and {}, but tedge-broker serves JetStream to one account only",
                        names[other],
                        account.name
                    );
                }
                jetstream = Some(importer);
            }
            for import in &account.imports {
                let exporter = index_of(&import.account).with_context(|| {
                    format!(
                        "Account {} imports from unknown account {}",
                        account.name, import.account
                    )
                })?;
                let exports = config
                    .accounts
                    .iter()
                    .find(|a| a.name == import.account)
                    .map(|a| a.exports.as_slice())
                    .unwrap_or_default();
                let export = exports
                    .iter()
                    .find(|e| {
                        e.kind == import.kind
                            && covers(e.subject.as_bytes(), import.subject.as_bytes())
                            && e.accounts
                                .as_ref()
                                .is_none_or(|allowed| allowed.contains(&account.name))
                    })
                    .with_context(|| {
                        format!(
                            "Account {} imports {} {} from account {}, which does not export it to {}",
                            account.name,
                            kind_name(import.kind),
                            import.subject,
                            import.account,
                            account.name
                        )
                    })?;
                let local = import.to.as_deref().unwrap_or(&import.subject);
                anyhow::ensure!(
                    mappable(import.subject.as_bytes(), local.as_bytes()),
                    "Account {}: cannot map {} to {}: the wildcards differ",
                    account.name,
                    import.subject,
                    local
                );
                let mapped = (local != import.subject).then(|| Bytes::from(local.to_string()));
                match import.kind {
                    // Published in the exporter on `subject`, delivered here on `to`
                    ExportKind::Stream => accounts[exporter].stream_routes.push(Route {
                        from: Bytes::from(import.subject.clone()),
                        to_account: importer,
                        to: mapped,
                        response_type: export.response_type,
                        response_threshold: export.response_threshold,
                    }),
                    // Sent here on `to`, delivered to the exporter on `subject`
                    ExportKind::Service => accounts[importer].service_imports.push(Route {
                        from: Bytes::from(local.to_string()),
                        to_account: exporter,
                        to: mapped.map(|_| Bytes::from(import.subject.clone())),
                        response_type: export.response_type,
                        response_threshold: export.response_threshold,
                    }),
                }
            }
        }
        let list: Vec<Arc<Account>> = accounts.into_iter().map(Arc::new).collect();
        let users = config
            .accounts
            .iter()
            .filter_map(|a| Some((list[index_of(&a.name)?].clone(), a.users.clone())))
            .collect();
        Ok(Arc::new(Accounts {
            list,
            users,
            jetstream,
            operator,
        }))
    }

    /// The users of the `accounts` block, by account
    pub fn users(&self) -> &[(Arc<Account>, Vec<UserConfig>)] {
        &self.users
    }

    pub fn global(&self) -> &Arc<Account> {
        &self.list[0]
    }

    /// The account of JetStream and MQTT: the JetStream account, or `$G`
    pub fn home(&self) -> &Arc<Account> {
        &self.list[self.jetstream.unwrap_or(0)]
    }

    pub fn get(&self, index: usize) -> &Arc<Account> {
        &self.list[index]
    }

    pub fn by_name(&self, name: &str) -> Option<&Arc<Account>> {
        self.list.iter().find(|a| a.name == name)
    }

    pub fn has_jetstream(&self, account: &Account) -> bool {
        self.jetstream == Some(account.index)
    }

    /// In operator mode, the trusted operators and their accounts
    pub fn operator(&self) -> Option<&Operator> {
        self.operator.as_ref()
    }

    /// Whether there are accounts besides `$G`
    pub fn configured(&self) -> bool {
        self.list.len() > 1
    }
}

fn kind_name(kind: ExportKind) -> &'static str {
    match kind {
        ExportKind::Stream => "stream",
        ExportKind::Service => "service",
    }
}

impl Account {
    /// Write access to the subscriptions; every change moves the generation on
    pub fn subs_write(&self) -> SubsWrite<'_> {
        SubsWrite {
            list: self.subs.write().unwrap(),
            generation: &self.generation,
        }
    }

    fn new(index: usize, name: &str) -> Account {
        Account {
            index,
            name: name.to_string(),
            subs: RwLock::new(Sublist::default()),
            generation: AtomicU64::new(0),
            stream_routes: Vec::new(),
            service_imports: Vec::new(),
            responses: Mutex::default(),
        }
    }

    /// A new reply subject in this account for a request whose responses
    /// go to `reply` in account `to_account`
    pub fn response_subject(&self, route: &Route, to_account: usize, reply: Bytes) -> Bytes {
        let mut subject = RESPONSE_PREFIX.to_vec();
        subject.extend(
            std::iter::repeat_with(fastrand::alphanumeric)
                .take(12)
                .map(|c| c as u8),
        );
        let subject = Bytes::from(subject);
        let now = Instant::now();
        let mut responses = self.responses.lock().unwrap();
        if responses.by_subject.len() >= responses.sweep_at.max(RESPONSE_SWEEP_ABOVE) {
            responses.by_subject.retain(|_, r| r.deadline > now);
            // Not again with the next request if most of them are still valid
            responses.sweep_at = responses.by_subject.len() * 2;
        }
        responses.by_subject.insert(
            subject.clone(),
            PendingResponse {
                to_account,
                reply,
                response_type: route.response_type,
                deadline: now + route.response_threshold,
            },
        );
        subject
    }

    /// Where a message published in this account on `subject` goes, if it
    /// is a response to a request from another account
    pub fn take_response(&self, subject: &[u8]) -> Option<(usize, Bytes)> {
        if !subject.starts_with(RESPONSE_PREFIX) {
            return None;
        }
        let responses = &mut self.responses.lock().unwrap().by_subject;
        let pending = responses.get(subject)?;
        if pending.deadline <= Instant::now() {
            responses.remove(subject);
            return None;
        }
        let target = (pending.to_account, pending.reply.clone());
        if pending.response_type == ResponseType::Singleton {
            responses.remove(subject);
        }
        Some(target)
    }

    /// Forgets a response subject that no responder got
    pub fn forget_response(&self, subject: &[u8]) {
        self.responses.lock().unwrap().by_subject.remove(subject);
    }

    #[cfg(test)]
    pub fn pending_responses(&self) -> usize {
        self.responses.lock().unwrap().by_subject.len()
    }
}

impl Route {
    pub fn matches(&self, subject: &[u8]) -> bool {
        subject_matches(&self.from, subject)
    }

    /// The subject a message on `subject` has in the target account
    pub fn map(&self, subject: &Bytes) -> Bytes {
        match &self.to {
            Some(to) => map_subject(&self.from, to, subject),
            None => subject.clone(),
        }
    }
}

/// Whether `to` has the same wildcards, in the same order, as `from`
fn mappable(from: &[u8], to: &[u8]) -> bool {
    let wildcards = |s: &[u8]| -> Vec<u8> {
        s.split(|b| *b == b'.')
            .filter_map(|t| match t {
                b"*" => Some(b'*'),
                b">" => Some(b'>'),
                _ => None,
            })
            .collect()
    };
    let to_wildcards = wildcards(to);
    to_wildcards.is_empty() || wildcards(from) == to_wildcards
}

/// Maps `subject`, which matches the pattern `from`, to the pattern `to`:
/// the tokens matched by the wildcards of `from` fill those of `to` in order
pub(crate) fn map_subject(from: &[u8], to: &[u8], subject: &[u8]) -> Bytes {
    let mut captured: Vec<&[u8]> = Vec::new();
    let mut tokens = subject.split(|b| *b == b'.');
    let mut rest_start = 0;
    for pattern in from.split(|b| *b == b'.') {
        match pattern {
            b">" => {
                captured.push(&subject[rest_start.min(subject.len())..]);
                break;
            }
            _ => {
                let Some(token) = tokens.next() else { break };
                rest_start += token.len() + 1;
                if pattern == b"*" {
                    captured.push(token);
                }
            }
        }
    }
    let mut captured = captured.into_iter();
    let mapped: Vec<&[u8]> = to
        .split(|b| *b == b'.')
        .map(|t| match t {
            b"*" | b">" => captured.next().unwrap_or(t),
            _ => t,
        })
        .collect();
    Bytes::from(mapped.join(&b'.'))
}

/// The reply to a JetStream API request from an account without JetStream
pub(crate) fn jetstream_not_enabled(api_subject: &[u8]) -> Bytes {
    let api = String::from_utf8_lossy(api_subject.strip_prefix(b"$JS.API.").unwrap_or_default())
        .to_ascii_lowercase();
    let tokens: Vec<&str> = api.split('.').collect();
    let kind = match tokens.as_slice() {
        ["info"] => "account_info".to_string(),
        ["stream", "msg", op, ..] => format!("stream_msg_{op}"),
        ["stream" | "consumer", op, ..] => format!("{}_{op}", tokens[0]),
        _ => "api".to_string(),
    };
    let kind = match kind.as_str() {
        "consumer_durable" => "consumer_create".to_string(),
        _ => kind,
    };
    Bytes::from(format!(
        "{{\"type\":\"io.nats.jetstream.api.v1.{kind}_response\",\"error\":{{\"code\":503,\"err_code\":10039,\"description\":\"JetStream not enabled for account\"}}}}"
    ))
}

/// Write access to the subscription index; changes the generation when dropped
pub(crate) struct SubsWrite<'a> {
    list: RwLockWriteGuard<'a, Sublist<Subscription>>,
    generation: &'a AtomicU64,
}

impl Drop for SubsWrite<'_> {
    fn drop(&mut self) {
        // Still under the lock: a lookup that saw the old generation cannot
        // have seen the change, and one that sees the new one has.
        self.generation.fetch_add(1, Ordering::Release);
    }
}

impl std::ops::Deref for SubsWrite<'_> {
    type Target = Sublist<Subscription>;

    fn deref(&self) -> &Self::Target {
        &self.list
    }
}

impl std::ops::DerefMut for SubsWrite<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.list
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ConfigError;

    fn accounts(text: &str) -> anyhow::Result<Arc<Accounts>> {
        let config: BrokerConfig = text.parse().map_err(|e: ConfigError| anyhow::anyhow!(e))?;
        Accounts::new(&config)
    }

    #[test]
    fn maps_subjects_by_their_wildcards() {
        let m = |from: &str, to: &str, s: &str| {
            String::from_utf8(map_subject(from.as_bytes(), to.as_bytes(), s.as_bytes()).to_vec())
                .unwrap()
        };
        assert_eq!(
            m("events.>", "from_b.events.>", "events.a.b"),
            "from_b.events.a.b"
        );
        assert_eq!(m("svc.*.x", "local.*", "svc.time.x"), "local.time");
        assert_eq!(m("a.*.*", "b.*.c.*", "a.1.2"), "b.1.c.2");
        assert_eq!(m("svc.time", "time", "svc.time"), "time");
        assert!(mappable(b"a.*", b"b.*"));
        assert!(mappable(b"a.*", b"literal"));
        assert!(!mappable(b"a.>", b"b.*"));
    }

    #[test]
    fn imports_are_checked_against_the_exports() {
        let base = |imports: &str, exports: &str| {
            format!(
                "accounts {{ A {{ imports: [{imports}] }}, B {{ exports: [{exports}] }}, C {{}} }}"
            )
        };
        let ok = accounts(&base(
            "{stream: {account: B, subject: \"e.x\"}, prefix: p}, {service: {account: B, subject: s}}",
            "{stream: \"e.>\"}, {service: s, accounts: [A]}",
        ))
        .unwrap();
        let b = ok.by_name("B").unwrap();
        assert_eq!(b.stream_routes.len(), 1);
        assert_eq!(b.stream_routes[0].map(&Bytes::from("e.x")), "p.e.x");
        let a = ok.by_name("A").unwrap();
        assert_eq!(a.service_imports[0].to_account, b.index);
        assert!(a.service_imports[0].matches(b"s"));
        // $G, A, B, C and $SYS
        assert!(ok.by_name(SYSTEM_ACCOUNT).is_some());
        assert_eq!(ok.home().name, GLOBAL_ACCOUNT);
        assert!(!ok.has_jetstream(a));

        for (imports, exports) in [
            (
                "{stream: {account: B, subject: \"f.x\"}}",
                "{stream: \"e.>\"}",
            ),
            (
                "{stream: {account: B, subject: \"e.>\"}}",
                "{stream: \"e.*\"}",
            ),
            (
                "{service: {account: B, subject: \"e.x\"}}",
                "{stream: \"e.>\"}",
            ),
            (
                "{service: {account: B, subject: s}}",
                "{service: s, accounts: [C]}",
            ),
            ("{stream: {account: X, subject: s}}", "{stream: s}"),
            (
                "{stream: {account: B, subject: \"e.>\"}, to: \"x.*\"}",
                "{stream: \"e.>\"}",
            ),
        ] {
            let err = accounts(&base(imports, exports)).err();
            assert!(err.is_some(), "{imports} / {exports}");
        }
    }

    #[test]
    fn jetstream_serves_one_account() {
        let a = accounts("accounts { A { jetstream: enabled }, B {} }").unwrap();
        assert_eq!(a.home().name, "A");
        assert!(a.has_jetstream(a.by_name("A").unwrap()));
        assert!(!a.has_jetstream(a.global()));
        let none = accounts("accounts { A {}, B {} }").unwrap();
        assert_eq!(none.home().name, GLOBAL_ACCOUNT);
        assert!(!none.has_jetstream(none.global()));
        let single = accounts("port: 4222").unwrap();
        assert!(single.has_jetstream(single.global()));
        assert!(!single.configured());
        let err = accounts("accounts { A { jetstream: enabled }, B { jetstream: enabled } }")
            .err()
            .unwrap();
        assert!(err.to_string().contains("one account"), "{err}");
        assert!(accounts("accounts { A {} }\nsystem_account: NOPE").is_err());
        let sys = accounts("accounts { A {} }\nsystem_account: A").unwrap();
        assert!(sys.by_name(SYSTEM_ACCOUNT).is_none());
    }

    #[test]
    fn forwards_singleton_responses_once_and_streamed_ones_until_the_deadline() {
        let account = Account::new(1, "B");
        let route = |response_type, threshold| Route {
            from: Bytes::from("svc"),
            to_account: 2,
            to: None,
            response_type,
            response_threshold: threshold,
        };
        let one = account.response_subject(
            &route(ResponseType::Singleton, Duration::from_secs(60)),
            2,
            Bytes::from("_INBOX.a"),
        );
        assert!(one.starts_with(b"_R_."));
        assert_eq!(
            account.take_response(&one),
            Some((2, Bytes::from("_INBOX.a")))
        );
        assert_eq!(account.take_response(&one), None);

        let many = account.response_subject(
            &route(ResponseType::Stream, Duration::from_secs(60)),
            2,
            Bytes::from("_INBOX.b"),
        );
        assert!(account.take_response(&many).is_some());
        assert!(account.take_response(&many).is_some());
        account.forget_response(&many);
        assert_eq!(account.take_response(&many), None);

        let expired = account.response_subject(
            &route(ResponseType::Stream, Duration::ZERO),
            2,
            Bytes::from("_INBOX.c"),
        );
        assert_eq!(account.take_response(&expired), None);
        assert_eq!(account.take_response(b"_INBOX.c"), None);
        assert_eq!(account.pending_responses(), 0);
    }

    #[test]
    fn pending_responses_are_not_looked_through_with_every_request() {
        let account = Account::new(1, "B");
        let request = |threshold| {
            let route = Route {
                from: Bytes::from("svc"),
                to_account: 2,
                to: None,
                response_type: ResponseType::Singleton,
                response_threshold: threshold,
            };
            account.response_subject(&route, 2, Bytes::from("_INBOX.a"));
        };
        let sweep_at = || account.responses.lock().unwrap().sweep_at;
        for _ in 0..=RESPONSE_SWEEP_ABOVE {
            request(Duration::from_secs(60));
        }
        assert_eq!(sweep_at(), 2 * RESPONSE_SWEEP_ABOVE);
        // The expired ones still go, just later
        for _ in 0..RESPONSE_SWEEP_ABOVE {
            request(Duration::ZERO);
        }
        assert_eq!(account.pending_responses(), RESPONSE_SWEEP_ABOVE + 2);
    }

    #[test]
    fn answers_jetstream_requests_of_other_accounts_with_error_10039() {
        let body = jetstream_not_enabled(b"$JS.API.INFO");
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            json["type"],
            "io.nats.jetstream.api.v1.account_info_response"
        );
        assert_eq!(json["error"]["err_code"], 10039);
        let json: serde_json::Value =
            serde_json::from_slice(&jetstream_not_enabled(b"$JS.API.STREAM.CREATE.S")).unwrap();
        assert_eq!(
            json["type"],
            "io.nats.jetstream.api.v1.stream_create_response"
        );
    }
}
