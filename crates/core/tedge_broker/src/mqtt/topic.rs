//! Mapping between MQTT topics and NATS subjects, following nats-server
//!
//! - the level separator `/` becomes the token separator `.`
//! - a `.` inside a level becomes `//`, so it survives the round trip
//! - an empty level becomes the token `/`
//! - the wildcards `+` and `#` become `*` and `>`; `a/#` also matches `a`
//!   itself, so it maps to the two subjects `a` and `a.>`

use bytes::Bytes;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum TopicError {
    #[error("Empty topic")]
    Empty,

    #[error("Topic contains a wildcard, a space or a NUL character")]
    InvalidCharacter,

    #[error("Wildcards must fill a whole level, and # must be the last level")]
    InvalidWildcard,
}

/// Converts the topic of an MQTT PUBLISH to a NATS subject
pub(crate) fn topic_to_subject(topic: &[u8]) -> Result<Bytes, TopicError> {
    if topic.is_empty() {
        return Err(TopicError::Empty);
    }
    if topic
        .iter()
        .any(|b| matches!(b, b'+' | b'#' | b' ' | b'\t' | 0))
    {
        return Err(TopicError::InvalidCharacter);
    }
    Ok(convert(topic))
}

/// Converts an MQTT topic filter to the NATS subjects that together match
/// the same topics
pub(crate) fn filter_to_subjects(filter: &[u8]) -> Result<Vec<Bytes>, TopicError> {
    if filter.is_empty() {
        return Err(TopicError::Empty);
    }
    if filter.iter().any(|b| matches!(b, b' ' | b'\t' | 0)) {
        return Err(TopicError::InvalidCharacter);
    }
    let levels: Vec<&[u8]> = filter.split(|b| *b == b'/').collect();
    for (i, level) in levels.iter().enumerate() {
        let wildcard = level.iter().any(|b| matches!(b, b'+' | b'#'));
        let alone = *level == b"+" || (*level == b"#" && i + 1 == levels.len());
        if wildcard && !alone {
            return Err(TopicError::InvalidWildcard);
        }
    }
    let subject = convert(filter);
    match subject.strip_suffix(b".>") {
        // `a/#` matches `a` as well as everything below it.
        Some(parent) => Ok(vec![subject.slice_ref(parent), subject]),
        None => Ok(vec![subject]),
    }
}

/// Converts a NATS subject back to an MQTT topic
pub(crate) fn subject_to_topic(subject: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(subject.len());
    for (i, token) in subject.split(|b| *b == b'.').enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        if token == b"/" {
            continue;
        }
        let mut rest = token;
        while let Some(pos) = rest.windows(2).position(|w| w == b"//") {
            out.extend_from_slice(&rest[..pos]);
            out.push(b'.');
            rest = &rest[pos + 2..];
        }
        out.extend_from_slice(rest);
    }
    Bytes::from(out)
}

fn convert(topic: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(topic.len() + 4);
    for (i, level) in topic.split(|b| *b == b'/').enumerate() {
        if i > 0 {
            out.push(b'.');
        }
        match level {
            b"" => out.push(b'/'),
            b"+" => out.push(b'*'),
            b"#" => out.push(b'>'),
            _ => {
                for b in level {
                    match b {
                        b'.' => out.extend_from_slice(b"//"),
                        _ => out.push(*b),
                    }
                }
            }
        }
    }
    Bytes::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    fn subject(topic: &str) -> String {
        String::from_utf8(topic_to_subject(topic.as_bytes()).unwrap().to_vec()).unwrap()
    }

    fn subjects(filter: &str) -> Vec<String> {
        filter_to_subjects(filter.as_bytes())
            .unwrap()
            .iter()
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect()
    }

    #[test]
    fn maps_topic_levels_to_subject_tokens() {
        assert_eq!(subject("te/device/main///m/"), "te.device.main././.m./");
        assert_eq!(subject("/leading"), "/.leading");
        assert_eq!(subject("v1.2/x"), "v1//2.x");
    }

    #[test]
    fn maps_subjects_back_to_the_original_topics() {
        for topic in ["te/device/main///m/", "/leading", "v1.2/x", "a", "a.b.c/d"] {
            let s = topic_to_subject(topic.as_bytes()).unwrap();
            assert_eq!(subject_to_topic(&s), topic.as_bytes());
        }
        assert_eq!(subject_to_topic(b"iot.dev7.cmd"), &b"iot/dev7/cmd"[..]);
    }

    #[test]
    fn maps_wildcard_filters() {
        assert_eq!(subjects("a/+/temp"), vec!["a.*.temp"]);
        assert_eq!(subjects("a/#"), vec!["a", "a.>"]);
        assert_eq!(subjects("#"), vec![">"]);
        assert_eq!(subjects("+/x/#"), vec!["*.x", "*.x.>"]);
    }

    #[test]
    fn rejects_invalid_topics_and_filters() {
        assert_eq!(topic_to_subject(b""), Err(TopicError::Empty));
        assert_eq!(topic_to_subject(b"a/+"), Err(TopicError::InvalidCharacter));
        assert_eq!(topic_to_subject(b"a b"), Err(TopicError::InvalidCharacter));
        assert_eq!(
            filter_to_subjects(b"a/#/b"),
            Err(TopicError::InvalidWildcard)
        );
        assert_eq!(
            filter_to_subjects(b"a/b+"),
            Err(TopicError::InvalidWildcard)
        );
    }
}
