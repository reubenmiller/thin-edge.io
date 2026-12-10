use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// How often tedge-broker syncs its store to disk: `always` (before each
/// acknowledgement) or at an interval (seconds, or a duration such as `500ms`)
#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(into = "String", try_from = "String")]
pub enum SyncInterval {
    Always,
    Every(Duration),
}

impl SyncInterval {
    /// The interval between syncs, `None` for `always`
    pub fn interval(&self) -> Option<Duration> {
        match self {
            SyncInterval::Always => None,
            SyncInterval::Every(duration) => Some(*duration),
        }
    }
}

#[derive(thiserror::Error, Debug)]
#[error("expected 'always' or a non-zero duration such as '1s' or '500ms', got '{0}'")]
pub struct InvalidSyncInterval(String);

impl FromStr for SyncInterval {
    type Err = InvalidSyncInterval;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let input = input.trim();
        if input.eq_ignore_ascii_case("always") {
            return Ok(SyncInterval::Always);
        }
        let duration = match input.parse::<u64>() {
            Ok(seconds) => Duration::from_secs(seconds),
            Err(_) => humantime::parse_duration(input)
                .map_err(|_| InvalidSyncInterval(input.to_owned()))?,
        };
        if duration.is_zero() {
            return Err(InvalidSyncInterval(input.to_owned()));
        }
        Ok(SyncInterval::Every(duration))
    }
}

impl TryFrom<String> for SyncInterval {
    type Error = InvalidSyncInterval;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<SyncInterval> for String {
    fn from(value: SyncInterval) -> Self {
        value.to_string()
    }
}

impl fmt::Display for SyncInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncInterval::Always => f.write_str("always"),
            SyncInterval::Every(duration) => {
                write!(f, "{}", humantime::format_duration(*duration))
            }
        }
    }
}

impl doku::Document for SyncInterval {
    fn ty() -> doku::Type {
        String::ty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_always_and_durations() {
        assert_eq!(
            "always".parse::<SyncInterval>().unwrap(),
            SyncInterval::Always
        );
        assert_eq!(
            "1s".parse::<SyncInterval>().unwrap(),
            SyncInterval::Every(Duration::from_secs(1))
        );
        assert_eq!(
            "2".parse::<SyncInterval>().unwrap(),
            SyncInterval::Every(Duration::from_secs(2))
        );
        assert_eq!(
            "500ms".parse::<SyncInterval>().unwrap(),
            SyncInterval::Every(Duration::from_millis(500))
        );
    }

    #[test]
    fn refuses_zero_and_nonsense() {
        for bad in ["0", "0s", "never", "", "-1s"] {
            assert!(bad.parse::<SyncInterval>().is_err(), "{bad}");
        }
    }

    #[test]
    fn displays_what_it_reads() {
        for text in ["always", "1s", "500ms", "2m"] {
            assert_eq!(text.parse::<SyncInterval>().unwrap().to_string(), text);
        }
    }
}
