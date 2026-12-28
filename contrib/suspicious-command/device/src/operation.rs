//! The operations given by the Cumulocity mapper to its operation checks, as JSON on stdin.

use anyhow::ensure;
use anyhow::Context;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::io::Read;
use std::sync::LazyLock;

const CONTRACT_VERSION: u32 = 1;

/// The operation whose text is run by a shell
const SHELL_OPERATION: &str = "c8y_Command";

/// The signature added by command-guard to the end of a command, as a comment
///
/// Only the characters of a signature are accepted, as anything else could be run too.
static SIGNATURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r" #sshsig:(?:v1:[0-9]+\.[0-9A-Za-z]+\.[0-9A-Za-z+/]+={0,2}|v2:[0-9A-Za-z+/]{104})[ \t\r\n]*$",
    )
    .expect("the pattern is valid")
});

/// The approval of an operation by command-guard, whose content is a single argument of the shell
static APPROVAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^command-guard approve [0-9A-Za-z_.-]+ '[^'[:cntrl:]]*'(?: --for [0-9]+)?$")
        .expect("the pattern is valid")
});

/// The part of a command the model can judge, if there is any
///
/// A signature or the JSON of an approval looks like nothing the model knows.
pub fn command_to_score(text: &str) -> Option<&str> {
    let end = SIGNATURE.find(text).map_or(text.len(), |m| m.start());
    let command = &text[..end];
    (!APPROVAL.is_match(command)).then_some(command)
}

#[derive(Debug, Deserialize)]
pub struct Operation {
    version: u32,
    /// The external id of the device or service the operation is sent to
    pub device: String,
    name: String,
    /// Not set for an operation received as SmartREST
    operation: Option<Value>,
}

impl Operation {
    pub fn read(mut input: impl Read) -> anyhow::Result<Self> {
        let mut bytes = Vec::new();
        input.read_to_end(&mut bytes)?;
        let operation: Self = serde_json::from_slice(&bytes).context("Invalid operation")?;
        ensure!(
            operation.version == CONTRACT_VERSION,
            "Unsupported version of the operation checks: {}",
            operation.version
        );
        Ok(operation)
    }

    /// Whether the operation runs a shell command, even one which [`Self::command`] cannot read
    pub fn is_shell(&self) -> bool {
        self.name == SHELL_OPERATION
    }

    /// The text run by a shell on the device
    pub fn command(&self) -> Option<&str> {
        let fragment = self.operation.as_ref()?.get(SHELL_OPERATION)?;
        fragment.get("text")?.as_str()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_out_a_signature() {
        let long = "A".repeat(104);
        for signature in [
            "v1:1800000000.0a1b2c.U1NIU0lH==".to_string(),
            format!("v2:{long}\n"),
        ] {
            let text = format!("uptime\nid #sshsig:{signature}");
            assert_eq!(command_to_score(&text), Some("uptime\nid"));
        }
    }

    #[test]
    fn keeps_what_only_looks_like_a_signature() {
        let long = "A".repeat(104);
        for text in [
            format!("uptime #sshsig:v2:{long}\nreboot"),
            format!("uptime #sshsig:v2:{long};reboot"),
            format!("uptime #sshsig:v2:{long}A"),
            "uptime #sshsig:v1:1.a.`reboot`".to_string(),
            "uptime #sshsig:v3:AAAA".to_string(),
        ] {
            assert_eq!(command_to_score(&text), Some(text.as_str()));
        }
    }

    #[test]
    fn scores_an_approval_only_when_it_runs_something_else_too() {
        let approval = r#"command-guard approve c8y_Restart '{"device":"$(a)"}'"#;
        assert_eq!(command_to_score(approval), None);
        assert_eq!(command_to_score(&format!("{approval} --for 60")), None);
        for text in [
            format!("{approval}; reboot"),
            format!("{approval}\nreboot"),
            format!("{approval}$(reboot)"),
            "command-guard approve c8y_Restart $(reboot)".to_string(),
        ] {
            assert_eq!(command_to_score(&text), Some(text.as_str()));
        }
    }

    #[test]
    fn refuses_an_unknown_version() {
        let input = r#"{"version":2,"device":"d","name":"n","operation":{}}"#;
        assert!(Operation::read(input.as_bytes()).is_err());
    }
}
