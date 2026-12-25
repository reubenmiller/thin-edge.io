//! Mapping between MQTT topics and NATS subjects, following nats-server
//!
//! - the level separator `/` becomes the token separator `.`
//! - a `.` inside a level becomes `//`, so it survives the round trip
//! - an empty level becomes the token `/`
//! - the wildcards `+` and `#` become `*` and `>`; `a/#` also matches `a`
//!   itself, so it maps to the two subjects `a` and `a.>`
//! - a level that is exactly `*` or `>` is refused: as a NATS token it would
//!   be a wildcard, not the literal topic level that MQTT means
//!
//! nats-server refuses MQTT topics with spaces, which cannot be in a subject.
//! mosquitto takes them, so here a space is carried as `/%20`. As with `//`,
//! the `/` cannot come from the topic itself, so the mapping stays reversible.
//! Topics with control characters are refused, as by mosquitto.

use bytes::Bytes;

/// Levels a topic or filter can have: 200 separators, as for mosquitto.
/// Topics are matched recursively, level by level, so there has to be a limit
/// ([crate::sublist::MAX_DEPTH]).
pub(crate) const MAX_LEVELS: usize = 201;

/// A space, which cannot be in a NATS subject, after a `/`
const SPACE: &[u8] = b"%20";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum TopicError {
    #[error("Empty topic")]
    Empty,

    #[error("Topic contains a wildcard, a control character or invalid UTF-8")]
    InvalidCharacter,

    #[error("A topic level cannot be exactly * or >, as these are NATS wildcards")]
    NatsWildcard,

    #[error("Wildcards must fill a whole level, and # must be the last level")]
    InvalidWildcard,

    #[error("More than {MAX_LEVELS} topic levels")]
    TooManyLevels,
}

/// Converts the topic of an MQTT PUBLISH to a NATS subject
pub(crate) fn topic_to_subject(topic: &[u8]) -> Result<Bytes, TopicError> {
    if topic.is_empty() {
        return Err(TopicError::Empty);
    }
    if topic.iter().any(|b| matches!(*b, b'+' | b'#')) || !is_text(topic) {
        return Err(TopicError::InvalidCharacter);
    }
    check_levels(topic)?;
    if has_nats_wildcard_level(topic) {
        return Err(TopicError::NatsWildcard);
    }
    Ok(convert(topic))
}

/// Converts an MQTT topic filter to the NATS subjects that together match
/// the same topics
pub(crate) fn filter_to_subjects(filter: &[u8]) -> Result<Vec<Bytes>, TopicError> {
    if filter.is_empty() {
        return Err(TopicError::Empty);
    }
    if !is_text(filter) {
        return Err(TopicError::InvalidCharacter);
    }
    check_levels(filter)?;
    if has_nats_wildcard_level(filter) {
        return Err(TopicError::NatsWildcard);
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
        while let Some(pos) = rest.iter().position(|b| *b == b'/') {
            out.extend_from_slice(&rest[..pos]);
            rest = &rest[pos + 1..];
            if let Some(after) = rest.strip_prefix(b"/") {
                out.push(b'.');
                rest = after;
            } else if let Some(after) = rest.strip_prefix(SPACE) {
                out.push(b' ');
                rest = after;
            } else {
                // Only in subjects of NATS clients
                out.push(b'/');
            }
        }
        out.extend_from_slice(rest);
    }
    Bytes::from(out)
}

/// The NATS queue group of a shared subscription: its whole filter, without
/// the spaces that a group name cannot have
pub(crate) fn queue_group(filter: &Bytes) -> Bytes {
    if !filter.contains(&b' ') {
        return filter.clone();
    }
    let mut out = Vec::with_capacity(filter.len() + 8);
    filter.iter().for_each(|b| put(&mut out, *b));
    Bytes::from(out)
}

/// Whether `topic` can be sent to an MQTT client. The subjects that NATS
/// clients publish to can hold bytes that a topic cannot.
pub(crate) fn is_valid_topic(topic: &[u8]) -> bool {
    !topic.is_empty()
        && topic.len() <= usize::from(u16::MAX)
        && !topic.iter().any(|b| matches!(*b, b'+' | b'#'))
        && is_text(topic)
}

/// UTF-8 without control characters and noncharacters. MQTT lets a receiver
/// disconnect for these ([MQTT-1.5.4]), which mosquitto and its clients do.
pub(crate) fn is_text(topic: &[u8]) -> bool {
    let refused = |c: char| {
        c.is_control() || matches!(c, '\u{fdd0}'..='\u{fdef}') || u32::from(c) & 0xfffe == 0xfffe
    };
    if topic.is_ascii() {
        return !topic.iter().any(u8::is_ascii_control);
    }
    std::str::from_utf8(topic).is_ok_and(|topic| !topic.contains(refused))
}

fn check_levels(topic: &[u8]) -> Result<(), TopicError> {
    match topic.iter().filter(|b| **b == b'/').count() {
        separators if separators < MAX_LEVELS => Ok(()),
        _ => Err(TopicError::TooManyLevels),
    }
}

/// Appends a byte of a level, a space as [SPACE]
fn put(out: &mut Vec<u8>, b: u8) {
    if b == b' ' {
        out.push(b'/');
        out.extend_from_slice(SPACE);
    } else {
        out.push(b);
    }
}

/// NATS wildcards are whole tokens, so only a level of exactly `*` or `>`
/// would change meaning; `a*` or `>b` stay literal
fn has_nats_wildcard_level(topic: &[u8]) -> bool {
    topic
        .split(|b| *b == b'/')
        .any(|level| level == b"*" || level == b">")
}

/// Converts a topic or filter without checking it
pub(crate) fn convert(topic: &[u8]) -> Bytes {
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
                        _ => put(&mut out, *b),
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
        assert_eq!(topic_to_subject(b"a\0"), Err(TopicError::InvalidCharacter));
        assert_eq!(
            filter_to_subjects(b"a\0/#"),
            Err(TopicError::InvalidCharacter)
        );
        assert_eq!(
            filter_to_subjects(b"a/#/b"),
            Err(TopicError::InvalidWildcard)
        );
        assert_eq!(
            filter_to_subjects(b"a/b+"),
            Err(TopicError::InvalidWildcard)
        );
    }

    #[test]
    fn refuses_the_characters_that_mosquitto_refuses() {
        for c in [
            '\0', '\t', '\n', '\r', '\x0c', '\x01', '\x1f', '\x7f', '\u{85}', '\u{fffe}',
            '\u{fdd0}',
        ] {
            let topic = format!("a{c}b");
            let refused = Err(TopicError::InvalidCharacter);
            assert_eq!(topic_to_subject(topic.as_bytes()), refused, "{topic:?}");
            let refused = Err(TopicError::InvalidCharacter);
            assert_eq!(filter_to_subjects(topic.as_bytes()), refused, "{topic:?}");
        }
        for c in ['\u{a0}', '\u{feff}', 'é', '😀'] {
            assert!(topic_to_subject(format!("a{c}b").as_bytes()).is_ok());
        }
    }

    #[test]
    fn spaces_survive_the_round_trip() {
        assert_eq!(subject("c8y/s/us/my child"), "c8y.s.us.my/%20child");
        assert_eq!(subject("a . b/ /c"), "a/%20///%20b./%20.c");
        assert_eq!(subjects("my child/#"), ["my/%20child", "my/%20child.>"]);
        for topic in [
            "c8y/s/us/my child",
            " ",
            " /. /./ .",
            // Not escapes, but the topic itself
            "a%20b/%20/.%20",
            "a.%20 b/ %20",
        ] {
            let subject = topic_to_subject(topic.as_bytes()).unwrap();
            assert!(crate::protocol::is_valid_publish_subject(&subject));
            assert_eq!(subject_to_topic(&subject), topic.as_bytes(), "{subject:?}");
        }
        // What NATS clients publish with a `/` is read as before
        assert_eq!(subject_to_topic(b"a/b.c/%41.d/"), &b"a/b/c/%41/d/"[..]);
        assert_eq!(
            queue_group(&Bytes::from("$share/my group/a b")),
            "$share/my/%20group/a/%20b"
        );
    }

    #[test]
    fn refuses_more_levels_than_mosquitto() {
        let topic = |levels: usize| vec!["a"; levels].join("/");
        for deep in [topic(202), topic(30_000), "/".repeat(65_535)] {
            let refused = Err(TopicError::TooManyLevels);
            assert_eq!(topic_to_subject(deep.as_bytes()), refused);
            assert_eq!(
                filter_to_subjects(deep.as_bytes()).map(|_| ()),
                Err(TopicError::TooManyLevels)
            );
        }
        assert!(topic_to_subject(topic(201).as_bytes()).is_ok());
        assert!(filter_to_subjects(topic(201).as_bytes()).is_ok());
    }

    #[test]
    fn tells_which_subjects_have_a_valid_topic() {
        assert!(is_valid_topic("te/device/é x".as_bytes()));
        for subject in [&b"a.+"[..], b"b.c#d", b"\xff\xfe", b"n\0l", b"a\x01"] {
            assert!(!is_valid_topic(&subject_to_topic(subject)), "{subject:?}");
        }
    }

    #[test]
    fn rejects_levels_that_would_be_nats_wildcards() {
        for topic in ["a/*", "*", ">", "a/>/b", "*/x"] {
            assert_eq!(
                topic_to_subject(topic.as_bytes()),
                Err(TopicError::NatsWildcard),
                "{topic}"
            );
            assert_eq!(
                filter_to_subjects(topic.as_bytes()),
                Err(TopicError::NatsWildcard),
                "{topic}"
            );
        }
        assert_eq!(filter_to_subjects(b"a/+/>"), Err(TopicError::NatsWildcard));
    }

    #[test]
    fn keeps_star_and_gt_inside_a_level_literal() {
        assert_eq!(subject("a*/>b/c>d"), "a*.>b.c>d");
        assert_eq!(subject_to_topic(b"a*.>b"), &b"a*/>b"[..]);
        assert_eq!(subjects("a*/#"), vec!["a*", "a*.>"]);
    }
}
