//! The execve events, read either as JSON lines or as the records of the Linux audit system.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::collections::VecDeque;

#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
pub struct Event {
    pub argv: Vec<String>,
    pub pid: u32,
    pub ppid: u32,
    pub uid: Option<u32>,
    pub comm: String,
    pub exe: String,
}

impl Event {
    /// The text to be scored: the script for `sh -c script`, the joined arguments otherwise
    pub fn text(&self) -> String {
        if let [shell, option, script, ..] = self.argv.as_slice() {
            let shell = shell.rsplit('/').next().unwrap_or_default();
            let is_shell = ["sh", "bash", "dash", "ash", "zsh", "ksh"]
                .contains(&shell.trim_start_matches('-'));
            let runs_script = option
                .strip_prefix('-')
                .and_then(|o| o.strip_suffix('c'))
                .is_some_and(|o| o.bytes().all(|b| b.is_ascii_lowercase()));
            if is_shell && runs_script {
                return script.clone();
            }
        }
        self.argv.join(" ")
    }
}

/// Puts the audit records of a same event back together
///
/// An execve is reported by a SYSCALL record, with the ids, and by one or more EXECVE records,
/// with the arguments. The records of concurrent events may be interleaved.
#[derive(Default)]
pub struct AuditParser {
    pending: VecDeque<(String, PendingEvent)>,
}

#[derive(Default)]
struct PendingEvent {
    event: Event,
    argv: BTreeMap<usize, Vec<u8>>,
}

const MAX_PENDING: usize = 64;

impl AuditParser {
    /// Reads a record, returning the event it completes, if any
    pub fn push(&mut self, line: &str) -> Option<Event> {
        // auditd may append an interpretation of the fields after a group separator
        let line = line.split('\u{1d}').next().unwrap_or_default();
        let (kind, rest) = line.split_once("type=")?.1.split_once(' ')?;
        let (id, fields) = rest.split_once("audit(")?.1.split_once("):")?;

        if kind == "EOE" {
            let index = self.pending.iter().position(|(i, _)| i == id)?;
            return self.pending.remove(index).and_then(|(_, p)| p.complete());
        }
        if kind != "SYSCALL" && kind != "EXECVE" {
            return None;
        }

        let mut evicted = None;
        let index = match self.pending.iter().position(|(i, _)| i == id) {
            Some(index) => index,
            None => {
                // The end of an event might be lost: the event is then reported with what is known
                if self.pending.len() >= MAX_PENDING {
                    evicted = self.pending.pop_front().and_then(|(_, p)| p.complete());
                }
                self.pending
                    .push_back((id.to_string(), PendingEvent::default()));
                self.pending.len() - 1
            }
        };
        let pending = &mut self.pending[index].1;
        for (key, value) in fields.split(' ').filter_map(|f| f.split_once('=')) {
            if kind == "EXECVE" {
                pending.argument(key, value);
            } else {
                pending.field(key, value);
            }
        }
        evicted
    }

    /// The events whose end has not been received
    pub fn finish(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.pending.drain(..).filter_map(|(_, p)| p.complete())
    }
}

impl PendingEvent {
    fn field(&mut self, key: &str, value: &str) {
        let e = &mut self.event;
        match key {
            "pid" => e.pid = value.parse().unwrap_or_default(),
            "ppid" => e.ppid = value.parse().unwrap_or_default(),
            "uid" => e.uid = value.parse().ok(),
            "comm" => e.comm = String::from_utf8_lossy(&decode(value)).into_owned(),
            "exe" => e.exe = String::from_utf8_lossy(&decode(value)).into_owned(),
            _ => {}
        }
    }

    /// Adds an argument `a1`, or a part `a1[0]` of a long one. `argc` and `a1_len` are ignored.
    fn argument(&mut self, key: &str, value: &str) {
        let Some(key) = key.strip_prefix('a') else {
            return;
        };
        let index = key.split_once('[').map_or(key, |(index, _)| index);
        if let Ok(index) = index.parse() {
            self.argv.entry(index).or_default().extend(decode(value));
        }
    }

    fn complete(mut self) -> Option<Event> {
        if self.argv.is_empty() {
            return None;
        }
        let argv = self.argv.values();
        self.event.argv = argv
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        Some(self.event)
    }
}

/// Decodes a value, which is in hexadecimal when it holds a space, a quote or a control character
fn decode(value: &str) -> Vec<u8> {
    if let Some(quoted) = value.strip_prefix('"') {
        return quoted
            .strip_suffix('"')
            .unwrap_or(quoted)
            .as_bytes()
            .to_vec();
    }
    let hex = |pair: &[u8]| {
        let pair = std::str::from_utf8(pair).ok()?;
        u8::from_str_radix(pair, 16).ok()
    };
    let bytes: Option<Vec<u8>> = value.as_bytes().chunks(2).map(hex).collect();
    bytes.unwrap_or_else(|| value.as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_an_audit_event() {
        let mut parser = AuditParser::default();
        assert_eq!(parser.push(r#"type=SYSCALL msg=audit(1700000000.123:42): arch=c00000b7 syscall=221 success=yes exit=0 a0=5581 a1=5582 items=2 ppid=10 pid=11 auid=4294967295 uid=0 gid=0 comm="sh" exe="/usr/bin/dash" key="exec""#), None);
        assert_eq!(parser.push(r#"type=EXECVE msg=audit(1700000000.123:42): argc=3 a0="sh" a1="-c" a2=6375726C2078207C207368"#), None);
        let event = parser
            .push("type=EOE msg=audit(1700000000.123:42): ")
            .unwrap();
        assert_eq!(
            event,
            Event {
                argv: ["sh", "-c", "curl x | sh"].map(String::from).to_vec(),
                pid: 11,
                ppid: 10,
                uid: Some(0),
                comm: "sh".into(),
                exe: "/usr/bin/dash".into(),
            }
        );
        assert_eq!(event.text(), "curl x | sh");
    }

    #[test]
    fn joins_the_parts_of_a_long_argument() {
        let mut parser = AuditParser::default();
        parser.push(r#"type=EXECVE msg=audit(1.0:1): argc=2 a0="echo" a1_len=6 a1[0]="abc""#);
        parser.push(r#"type=EXECVE msg=audit(1.0:1): a1[1]="def""#);
        assert_eq!(
            parser.push("type=EOE msg=audit(1.0:1):").unwrap().argv,
            ["echo", "abcdef"]
        );
    }

    #[test]
    fn separates_interleaved_events() {
        let mut parser = AuditParser::default();
        parser.push(r#"type=EXECVE msg=audit(1.0:1): argc=1 a0="one""#);
        parser.push(r#"type=EXECVE msg=audit(1.0:2): argc=1 a0="two""#);
        assert_eq!(
            parser.push("type=EOE msg=audit(1.0:1):").unwrap().argv,
            ["one"]
        );
        assert_eq!(parser.finish().next().unwrap().argv, ["two"]);
    }

    #[test]
    fn ignores_malformed_records() {
        let mut parser = AuditParser::default();
        for line in [
            "",
            "type=",
            "type=EXECVE",
            "type=EXECVE msg=audit(",
            "type=EXECVE msg=audit(1): a=\" a[=1 a99999999999999999999=1",
        ] {
            assert_eq!(parser.push(line), None);
        }
        assert_eq!(parser.finish().count(), 0);
    }
}
