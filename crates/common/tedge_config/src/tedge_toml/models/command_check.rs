use std::str::FromStr;
use strum_macros::Display;

/// What to do with a shell command which looks harmful
#[derive(
    Debug, Display, Clone, Copy, Eq, PartialEq, doku::Document, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
#[strum(serialize_all = "kebab-case")]
pub enum CommandCheckMode {
    Reject,
    Warn,
    Off,
}

#[derive(thiserror::Error, Debug)]
#[error(
    "Failed to parse command check mode: {input}. Supported values are: 'reject', 'warn' or 'off'"
)]
pub struct InvalidCommandCheckMode {
    input: String,
}

impl FromStr for CommandCheckMode {
    type Err = InvalidCommandCheckMode;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        match input {
            "reject" => Ok(CommandCheckMode::Reject),
            "warn" => Ok(CommandCheckMode::Warn),
            "off" => Ok(CommandCheckMode::Off),
            _ => Err(InvalidCommandCheckMode {
                input: input.to_string(),
            }),
        }
    }
}
