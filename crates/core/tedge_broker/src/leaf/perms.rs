//! The permissions a hub gives the leaf
//!
//! When the user the leaf signs in as has permissions, the hub sends them in
//! the INFO that confirms the connection, from the leaf's side: `import` (the
//! user's subscribe permissions: what the leaf may ask for with `LS+`) and
//! `export` (the user's publish permissions: what the leaf may send). The hub
//! closes the connection as a protocol violation when the leaf announces a
//! literal subject or sends a message outside them, so the leaf keeps to them,
//! as nats-server does:
//!
//! - a subscription is announced when an `import` allow pattern matches it or,
//!   for one with wildcards, when it matches an allow pattern (`>` is announced
//!   to a hub that allows `down.>`; the hub sends only what it allows), and no
//!   deny pattern matches it;
//! - a message is sent when an `export` allow pattern matches its subject and
//!   no deny pattern does.
//!
//! Queue-specific permissions (`"subject queue"` entries) are not supported:
//! such an entry is treated as a pattern that matches nothing.

use crate::jetstream::api::subject_matches;
use bytes::Bytes;
use serde_json::Value;

/// Allow and deny patterns of one direction
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct SubjectPermission {
    /// `None` allows everything that is not denied
    allow: Option<Vec<Bytes>>,
    deny: Vec<Bytes>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct HubPermissions {
    import: SubjectPermission,
    export: SubjectPermission,
}

impl HubPermissions {
    /// The permissions in a hub's INFO, if it sends any
    pub fn from_info(info: &Value) -> Option<HubPermissions> {
        let import = info.get("import").filter(|v| !v.is_null());
        let export = info.get("export").filter(|v| !v.is_null());
        if import.is_none() && export.is_none() {
            return None;
        }
        Some(HubPermissions {
            import: import.map(SubjectPermission::from_json).unwrap_or_default(),
            export: export.map(SubjectPermission::from_json).unwrap_or_default(),
        })
    }

    /// Whether the hub lets the leaf subscribe to `subject` (`LS+`)
    pub fn may_import(&self, subject: &[u8]) -> bool {
        let p = &self.import;
        let allowed = p.allow.as_ref().is_none_or(|allow| {
            allow.iter().any(|a| subject_matches(a, subject))
                || (has_wildcard(subject) && allow.iter().any(|a| subject_matches(subject, a)))
        });
        allowed && !p.deny.iter().any(|d| subject_matches(d, subject))
    }

    /// Whether a message the hub sends on `subject` is denied to the leaf
    pub fn denies_import(&self, subject: &[u8]) -> bool {
        self.import.deny.iter().any(|d| subject_matches(d, subject))
    }

    /// Whether the hub lets the leaf send a message on `subject`
    pub fn may_export(&self, subject: &[u8]) -> bool {
        let p = &self.export;
        p.allow
            .as_ref()
            .is_none_or(|allow| allow.iter().any(|a| subject_matches(a, subject)))
            && !p.deny.iter().any(|d| subject_matches(d, subject))
    }
}

impl SubjectPermission {
    fn from_json(value: &Value) -> SubjectPermission {
        let list = |key: &str| -> Vec<Bytes> {
            value[key]
                .as_array()
                .map(|subjects| {
                    subjects
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| Bytes::from(s.to_string()))
                        .collect()
                })
                .unwrap_or_default()
        };
        let allow = list("allow");
        SubjectPermission {
            // An empty allow list allows everything, as in nats-server
            allow: (!allow.is_empty()).then_some(allow),
            deny: list("deny"),
        }
    }
}

fn has_wildcard(subject: &[u8]) -> bool {
    subject
        .split(|b| *b == b'.')
        .any(|t| t == b"*" || t == b">")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn perms(info: Value) -> HubPermissions {
        HubPermissions::from_info(&info).expect("permissions")
    }

    #[test]
    fn no_permissions_without_import_or_export() {
        assert_eq!(HubPermissions::from_info(&json!({"server_id": "X"})), None);
        assert_eq!(
            HubPermissions::from_info(&json!({"import": null, "export": null})),
            None
        );
    }

    #[test]
    fn imports_what_the_allow_list_matches_and_wider_wildcards() {
        let p = perms(json!({
            "import": {"allow": ["down.>", "cmd.*"], "deny": ["down.secret.>"]},
            "export": {"allow": ["up.>"]},
        }));
        assert!(p.may_import(b"down.x"));
        assert!(p.may_import(b"down.*"));
        assert!(p.may_import(b"cmd.a"));
        // wider than an allowed pattern: announced, the hub prunes
        assert!(p.may_import(b">"));
        assert!(p.may_import(b"down.>"));
        assert!(p.may_import(b"cmd.*"));
        assert!(!p.may_import(b"other.x"));
        assert!(!p.may_import(b"_INBOX.>"));
        assert!(!p.may_import(b"$JS.ACK.>"));
        assert!(!p.may_import(b"te.>"));
        assert!(!p.may_import(b"cmd.a.b"));
        assert!(!p.may_import(b"down.secret.x"));
        assert!(!p.may_import(b"down.secret.>"));
        assert!(p.denies_import(b"down.secret.x"));
        assert!(!p.denies_import(b"down.x"));
    }

    #[test]
    fn exports_what_the_allow_list_matches_less_the_deny_list() {
        let p = perms(json!({
            "export": {"allow": ["up.>", "evt.*"], "deny": ["up.private.>"]},
        }));
        assert!(p.may_export(b"up.a.b"));
        assert!(p.may_export(b"evt.x"));
        assert!(!p.may_export(b"evt.x.y"));
        assert!(!p.may_export(b"up.private.x"));
        assert!(!p.may_export(b"other"));
        // no import section: every subscription may be announced
        assert!(p.may_import(b"anything.>"));
    }

    #[test]
    fn deny_only_and_empty_allow_lists_allow_the_rest() {
        let p = perms(json!({
            "import": {"allow": [], "deny": ["secret.>"]},
            "export": {"deny": ["secret.>"]},
        }));
        assert!(p.may_import(b"a.b"));
        assert!(!p.may_import(b"secret.x"));
        assert!(p.may_export(b"a.b"));
        assert!(!p.may_export(b"secret.x"));
    }
}
