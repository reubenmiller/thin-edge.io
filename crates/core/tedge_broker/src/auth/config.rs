//! The `accounts` block and `allow_responses` permissions of the
//! nats-server configuration
//!
//! ```text
//! accounts {
//!   A {
//!     users: [{user: a, password: a}]
//!     imports: [
//!       {stream: {account: B, subject: "events.>"}, prefix: "from_b"}
//!       {service: {account: B, subject: "svc.time"}, to: "time"}
//!     ]
//!     jetstream: enabled
//!   }
//!   B {
//!     users: [{nkey: UDXU4RCSJNZOIQHZNWXHXORDPRTGNJAHAHFRGZNEEJCPQTT2M7NLCNF4}]
//!     exports: [
//!       {stream: "events.>"}
//!       {service: "svc.time", accounts: [A], response_type: singleton}
//!     ]
//!   }
//! }
//! ```

use crate::auth::jwt::OperatorConfig;
use crate::auth::jwt::Resolver;
use crate::conf::Value;
use crate::config::apply_default_permissions;
use crate::config::invalid;
use crate::config::map;
use crate::config::read_permissions;
use crate::config::read_users;
use crate::config::restriction;
use crate::config::scalar;
use crate::config::seconds;
use crate::config::subjects;
use crate::config::ConfigError;
use crate::config::Permissions;
use crate::config::UserConfig;
use std::time::Duration;

/// nats-server's defaults for `allow_responses: true`
pub(crate) const DEFAULT_RESPONSE_MAX: i64 = 1;
pub(crate) const DEFAULT_RESPONSE_EXPIRES: Duration = Duration::from_secs(120);
/// How long an exporter may take to answer a service request
pub(crate) const DEFAULT_RESPONSE_THRESHOLD: Duration = Duration::from_secs(120);

/// May publish to reply subjects of received requests: up to `max`
/// messages (none if `max` is negative) within `expires` (`ZERO`: forever)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ResponsePermission {
    pub max: i64,
    pub expires: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AccountConfig {
    pub name: String,
    pub users: Vec<UserConfig>,
    pub exports: Vec<ExportConfig>,
    pub imports: Vec<ImportConfig>,
    pub jetstream: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExportKind {
    Stream,
    Service,
}

/// How many responses a service import forwards for one request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseType {
    Singleton,
    /// Any number, until the response threshold
    Stream,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExportConfig {
    pub kind: ExportKind,
    pub subject: String,
    /// Accounts that may import it; any account if `None`
    pub accounts: Option<Vec<String>>,
    pub response_type: ResponseType,
    pub response_threshold: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ImportConfig {
    pub kind: ExportKind,
    /// The exporting account
    pub account: String,
    /// The subject in the exporting account
    pub subject: String,
    /// The subject in the importing account; `subject` if `None`
    pub to: Option<String>,
}

/// `accounts { NAME { ... } ... }`
pub(crate) fn read_accounts(
    key: &str,
    value: &Value,
    ignored: &mut Vec<String>,
) -> Result<Vec<AccountConfig>, ConfigError> {
    let mut accounts = Vec::new();
    for (name, value) in map(key, value)? {
        if accounts.iter().any(|a: &AccountConfig| &a.name == name) {
            return Err(ConfigError::InvalidValue {
                key: "accounts".into(),
                line: value.line(),
                value: format!("{name} (defined twice)"),
            });
        }
        let mut account = AccountConfig {
            name: name.clone(),
            users: Vec::new(),
            exports: Vec::new(),
            imports: Vec::new(),
            jetstream: false,
        };
        let mut permissions = Permissions::default();
        for (key, value) in map(name, value)? {
            match key.as_str() {
                "users" | "nkeys" => account.users.extend(read_users(key, value)?),
                "default_permissions" => permissions = read_permissions(key, value)?,
                "exports" => {
                    for export in list(key, value)? {
                        account.exports.push(read_export(export, ignored)?);
                    }
                }
                "imports" => {
                    for import in list(key, value)? {
                        account.imports.push(read_import(import, ignored)?);
                    }
                }
                "jetstream" => account.jetstream = read_jetstream(key, value)?,
                "mappings" | "maps" | "limits" | "msg_trace" | "trace_dest" => {
                    ignored.push(format!("accounts.{name}.{key}"))
                }
                _ => return Err(restriction(&format!("accounts.{name}"), key, value)),
            }
        }
        apply_default_permissions(&mut account.users, &permissions);
        accounts.push(account);
    }
    Ok(accounts)
}

fn list<'a>(key: &str, value: &'a Value) -> Result<&'a [Value], ConfigError> {
    match value {
        Value::List(items, _) => Ok(items),
        _ => Err(invalid(key, value)),
    }
}

/// `enabled`, `true`, or a block of limits (which are not enforced)
fn read_jetstream(key: &str, value: &Value) -> Result<bool, ConfigError> {
    match value {
        Value::Map(_, _) => Ok(true),
        _ => match scalar(key, value)? {
            "enabled" | "enable" | "true" | "on" | "yes" => Ok(true),
            "disabled" | "disable" | "false" | "off" | "no" => Ok(false),
            _ => Err(invalid(key, value)),
        },
    }
}

fn read_export(value: &Value, ignored: &mut Vec<String>) -> Result<ExportConfig, ConfigError> {
    let mut export = ExportConfig {
        kind: ExportKind::Stream,
        subject: String::new(),
        accounts: None,
        response_type: ResponseType::Singleton,
        response_threshold: DEFAULT_RESPONSE_THRESHOLD,
    };
    for (key, value) in map("exports", value)? {
        match key.as_str() {
            "stream" => export.subject = scalar(key, value)?.to_string(),
            "service" => {
                export.kind = ExportKind::Service;
                export.subject = scalar(key, value)?.to_string();
            }
            "accounts" => export.accounts = Some(subjects(key, value)?),
            "response_type" | "response" => {
                export.response_type = match scalar(key, value)?.to_ascii_lowercase().as_str() {
                    "singleton" | "single" => ResponseType::Singleton,
                    "stream" | "streamed" | "chunked" | "chunk" => ResponseType::Stream,
                    _ => return Err(invalid(key, value)),
                }
            }
            "response_threshold" | "threshold" | "response_max_time" | "response_time" => {
                export.response_threshold = seconds(key, value)?
            }
            "latency" | "allow_trace" => ignored.push(format!("exports.{key}")),
            _ => return Err(restriction("exports", key, value)),
        }
    }
    if export.subject.is_empty() {
        return Err(ConfigError::Missing {
            block: "exports".into(),
            key: "stream or service".into(),
        });
    }
    Ok(export)
}

fn read_import(value: &Value, ignored: &mut Vec<String>) -> Result<ImportConfig, ConfigError> {
    let mut import = ImportConfig {
        kind: ExportKind::Stream,
        account: String::new(),
        subject: String::new(),
        to: None,
    };
    let mut prefix = None;
    for (key, value) in map("imports", value)? {
        match key.as_str() {
            "stream" | "service" => {
                if key == "service" {
                    import.kind = ExportKind::Service;
                }
                for (k, v) in map(key, value)? {
                    match k.as_str() {
                        "account" => import.account = scalar(k, v)?.to_string(),
                        "subject" => import.subject = scalar(k, v)?.to_string(),
                        _ => return Err(restriction(&format!("imports.{key}"), k, v)),
                    }
                }
            }
            "prefix" => prefix = Some(scalar(key, value)?.to_string()),
            "to" | "local_subject" => import.to = Some(scalar(key, value)?.to_string()),
            "share" | "allow_trace" => ignored.push(format!("imports.{key}")),
            _ => return Err(restriction("imports", key, value)),
        }
    }
    let missing = |key: &str| ConfigError::Missing {
        block: "imports".into(),
        key: key.into(),
    };
    if import.account.is_empty() {
        return Err(missing("account"));
    }
    if import.subject.is_empty() {
        return Err(missing("subject"));
    }
    if let Some(prefix) = prefix {
        import.to = Some(format!("{prefix}.{}", import.subject));
    }
    Ok(import)
}

/// `operator`, `resolver` and `resolver_preload`, if any is set
pub(crate) fn read_operator(
    entries: &[(&str, &Value)],
) -> Result<Option<OperatorConfig>, ConfigError> {
    if entries.is_empty() {
        return Ok(None);
    }
    let mut operators = Vec::new();
    let mut resolver = None;
    let mut preload = Vec::new();
    for (key, value) in entries {
        match *key {
            "resolver" | "account_resolver" | "accounts_resolver" => {
                resolver = Some(match value {
                    Value::Map(entries, _) => {
                        let mut dir = None;
                        for (k, v) in entries {
                            match k.as_str() {
                                "dir" => dir = Some(scalar(k, v)?.into()),
                                // The directory is read at start: `full` and
                                // `cache` behave the same
                                "type" => match scalar(k, v)?.to_ascii_lowercase().as_str() {
                                    "full" | "cache" => {}
                                    _ => return Err(invalid(k, v)),
                                },
                                _ => {}
                            }
                        }
                        Resolver::Directory(dir.ok_or_else(|| ConfigError::Missing {
                            block: "resolver".into(),
                            key: "dir".into(),
                        })?)
                    }
                    _ => match scalar(key, value)? {
                        "MEMORY" | "memory" => Resolver::Memory(Vec::new()),
                        _ => return Err(invalid(key, value)),
                    },
                })
            }
            "resolver_preload" => {
                for (account, jwt) in map(key, value)? {
                    preload.push((account.clone(), scalar(account, jwt)?.to_string()));
                }
            }
            _ => operators.extend(subjects(key, value)?),
        }
    }
    let missing = |key: &str| ConfigError::Missing {
        block: "operator mode".into(),
        key: key.into(),
    };
    if operators.is_empty() {
        return Err(missing("operator"));
    }
    let resolver = match resolver.ok_or_else(|| missing("resolver"))? {
        Resolver::Memory(_) => Resolver::Memory(preload),
        dir => dir,
    };
    Ok(Some(OperatorConfig {
        operators,
        resolver,
    }))
}

/// `allow_responses: true`, or `{max: 5, expires: "1m"}`
pub(crate) fn read_responses(
    key: &str,
    value: &Value,
) -> Result<Option<ResponsePermission>, ConfigError> {
    let mut perm = ResponsePermission {
        max: 0,
        expires: Duration::ZERO,
    };
    match value {
        Value::Map(entries, _) => {
            for (key, value) in entries {
                match key.as_str() {
                    "max" | "max_msgs" | "max_messages" | "max_responses" => {
                        perm.max = scalar(key, value)?
                            .parse()
                            .map_err(|_| invalid(key, value))?
                    }
                    "expires" | "expiration" | "ttl" => perm.expires = seconds(key, value)?,
                    _ => return Err(invalid(key, value)),
                }
            }
        }
        _ => match scalar(key, value)? {
            "true" | "yes" | "on" | "enabled" => {}
            "false" | "no" | "off" | "disabled" => return Ok(None),
            _ => return Err(invalid(key, value)),
        },
    }
    if perm.max == 0 {
        perm.max = DEFAULT_RESPONSE_MAX;
    }
    if perm.expires.is_zero() {
        perm.expires = DEFAULT_RESPONSE_EXPIRES;
    }
    Ok(Some(perm))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BrokerConfig;
    use pretty_assertions::assert_eq;

    #[test]
    fn reads_accounts_with_exports_imports_and_jetstream() {
        let config: BrokerConfig = r#"
            accounts {
              A: {
                users: [{user: a, password: a}]
                imports: [
                  {stream: {account: B, subject: "events.>"}, prefix: "from_b"}
                  {service: {account: B, subject: "svc.time"}, to: "time"}
                ]
                jetstream: enabled
              }
              B {
                users = [{nkey: UABC}]
                exports = [
                  {stream: "events.>"}
                  {service: "svc.time", accounts: [A], response_type: chunked, response_threshold: "5s"}
                ]
              }
            }
            system_account: SYS
        "#
        .parse()
        .unwrap();
        assert_eq!(config.system_account.as_deref(), Some("SYS"));
        let [a, b] = config.accounts.as_slice() else {
            panic!("{:?}", config.accounts)
        };
        assert_eq!(a.name, "A");
        assert!(a.jetstream);
        assert_eq!(a.users[0].name, "a");
        assert_eq!(
            a.imports,
            vec![
                ImportConfig {
                    kind: ExportKind::Stream,
                    account: "B".into(),
                    subject: "events.>".into(),
                    to: Some("from_b.events.>".into()),
                },
                ImportConfig {
                    kind: ExportKind::Service,
                    account: "B".into(),
                    subject: "svc.time".into(),
                    to: Some("time".into()),
                },
            ]
        );
        assert!(!b.jetstream);
        assert_eq!(b.users[0].nkey.as_deref(), Some("UABC"));
        assert_eq!(
            b.exports[1],
            ExportConfig {
                kind: ExportKind::Service,
                subject: "svc.time".into(),
                accounts: Some(vec!["A".into()]),
                response_type: ResponseType::Stream,
                response_threshold: Duration::from_secs(5),
            }
        );
        assert!(config.ignored.is_empty(), "{:?}", config.ignored);
    }

    #[test]
    fn allow_responses_defaults_to_one_response_within_two_minutes() {
        let config: BrokerConfig = r#"
            authorization { users: [
              {user: a, password: a, permissions: {subscribe: "svc", allow_responses: true}}
              {user: b, password: b, permissions: {publish: "x", allow_responses: {max: 3}}}
              {user: c, password: c, permissions: {allow_responses: {expires: "1s", max: -1}}}
              {user: d, password: d, permissions: {allow_responses: false}}
            ]}
        "#
        .parse()
        .unwrap();
        let users = config.auth.unwrap().users;
        let perms: Vec<_> = users.iter().map(|u| u.permissions.responses).collect();
        assert_eq!(
            perms,
            vec![
                Some(ResponsePermission {
                    max: 1,
                    expires: DEFAULT_RESPONSE_EXPIRES
                }),
                Some(ResponsePermission {
                    max: 3,
                    expires: DEFAULT_RESPONSE_EXPIRES
                }),
                Some(ResponsePermission {
                    max: -1,
                    expires: Duration::from_secs(1)
                }),
                None,
            ]
        );
        // Without publish permissions, only responses may be published
        assert_eq!(users[0].permissions.publish.allow, Some(vec![]));
        assert_eq!(users[1].permissions.publish.allow, Some(vec!["x".into()]));
        assert_eq!(users[3].permissions.publish.allow, None);
    }

    #[test]
    fn rejects_incomplete_imports_and_duplicate_accounts() {
        let err = "accounts { A { imports: [{stream: {subject: x}}] } }"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert!(matches!(err, ConfigError::Missing { .. }), "{err}");
        let err = "accounts { A {}, A {} }"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }), "{err}");
        let err = "authorization { users: [{nkey: UABC, password: x}] }"
            .parse::<BrokerConfig>()
            .unwrap_err();
        assert!(matches!(err, ConfigError::InvalidValue { .. }), "{err}");
    }
}
