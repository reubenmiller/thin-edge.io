//! The operations given by the Cumulocity mapper to its operation checks, as JSON on stdin.

use anyhow::ensure;
use anyhow::Context;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use std::io::Read;

const CONTRACT_VERSION: u32 = 1;

/// The operation whose text is run by a shell, and which can thus carry a signature
const SHELL_OPERATION: &str = "c8y_Command";

/// The operations whose description is known to be ignored by the mapper.
/// The file of a custom operation can pass any field to a script.
const BUILT_IN_OPERATIONS: [&str; 8] = [
    "c8y_DeviceProfile",
    "c8y_DownloadConfigFile",
    "c8y_Firmware",
    "c8y_LogfileRequest",
    "c8y_Restart",
    "c8y_ServiceCommand",
    "c8y_SoftwareUpdate",
    "c8y_UploadConfigFile",
];

#[derive(Debug, Deserialize)]
pub struct Operation {
    version: u32,
    /// The external id of the device or service the operation is sent to
    pub device: String,
    pub name: String,
    #[serde(flatten)]
    received: Received,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Received {
    Operation(serde_json::Map<String, Value>),
    SmartRest(String),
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

    /// The text run by a shell on the device, if this is what the operation is about
    pub fn command(&self) -> Option<&str> {
        match &self.received {
            Received::Operation(fields) if self.is_shell() => {
                fields.get(SHELL_OPERATION)?.get("text")?.as_str()
            }
            _ => None,
        }
    }

    /// What has to be approved: the target of the operation and all it asks for,
    /// without what differs each time the same operation is sent
    ///
    /// Only fields known not to change what is done are left out.
    pub fn content(&self) -> Value {
        let device = &self.device;
        match &self.received {
            Received::Operation(fields) => {
                let mut fields = fields.clone();
                for name in [
                    "id",
                    "status",
                    "creationTime",
                    "delivery",
                    // These identify the target, as `device`
                    "agentId",
                    "deviceId",
                    "externalSource",
                ] {
                    fields.remove(name);
                }
                if BUILT_IN_OPERATIONS.contains(&self.name.as_str()) {
                    fields.remove("description");
                }
                // Cumulocity proposes another period for each request
                if let Some(Value::Object(log)) = fields.get_mut("c8y_LogfileRequest") {
                    log.remove("dateFrom");
                    log.remove("dateTo");
                }
                json!({ "device": device, "operation": fields })
            }
            Received::SmartRest(line) => match remote_access_address(line) {
                Some((host, port)) => json!({ "device": device, "host": host, "port": port }),
                None => json!({ "device": device, "smartrest": line }),
            },
        }
    }
}

/// The address a remote access request connects to
///
/// The request is `530,<device>,<host>,<port>,<connection key>`, with a new key for each session.
fn remote_access_address(line: &str) -> Option<(&str, &str)> {
    let fields: Vec<&str> = line.trim().split(',').collect();
    match fields.as_slice() {
        ["530", _, host, port, _] => Some((host, port)),
        _ => None,
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    #[test]
    fn only_the_text_of_a_json_shell_operation_is_a_command() {
        let shell = json!({"c8y_Command": {"text": "uptime"}});
        assert_eq!(
            received("c8y_Command", shell.clone()).command(),
            Some("uptime")
        );
        // The mapper acts on the operation it names, whatever the other fields are
        assert_eq!(received("c8y_Restart", shell).command(), None);
        assert_eq!(smartrest("c8y_Command", "511,dev01,uptime").command(), None);
    }

    #[test]
    fn refuses_an_unknown_version_and_an_operation_without_content() {
        for input in [
            r#"{"version":2,"device":"d","name":"n","operation":{}}"#,
            r#"{"version":1,"device":"d","name":"n"}"#,
            "",
        ] {
            assert!(Operation::read(input.as_bytes()).is_err(), "{input}");
        }
    }

    #[test]
    fn an_operation_sent_again_has_the_same_content() {
        let sent = |id: &str, from: &str| {
            let fields = json!({
                "id": id, "status": "PENDING", "creationTime": id, "delivery": {"time": id},
                "deviceId": "1", "agentId": "1", "externalSource": {"externalId": "dev01"},
                "description": id,
                "c8y_LogfileRequest": {"logFile": "agent", "dateFrom": from, "dateTo": from},
            });
            received("c8y_LogfileRequest", fields).content()
        };
        assert_eq!(sent("1", "a"), sent("2", "b"));
        assert_eq!(
            sent("1", "a"),
            json!({"device": "dev01", "operation": {"c8y_LogfileRequest": {"logFile": "agent"}}})
        );
    }

    #[test]
    fn whatever_can_change_what_is_done_is_part_of_the_content() {
        let profile =
            |name: &str| json!({"profileName": name, "c8y_DeviceProfile": {"software": []}});
        let custom = |text: &str| json!({"description": text, "my_op": {}});
        for (name, a, b) in [
            ("c8y_DeviceProfile", profile("a"), profile("b")),
            ("my_op", custom("a"), custom("b")),
        ] {
            assert_ne!(received(name, a).content(), received(name, b).content());
        }
        let mut child = received("c8y_Restart", json!({"c8y_Restart": {}}));
        let main = child.content();
        child.device = "child01".to_string();
        assert_ne!(child.content(), main);
    }

    #[test]
    fn a_remote_access_is_identified_by_its_address() {
        let content = |line| smartrest("c8y_RemoteAccessConnect", line).content();
        let expected = json!({"device": "dev01", "host": "127.0.0.1", "port": "22"});
        assert_eq!(content("530,dev01,127.0.0.1,22,key-1"), expected);
        assert_eq!(content("530,dev01,127.0.0.1,22,key-2\n"), expected);
        assert_ne!(content("530,dev01,10.0.0.1,22,key-1"), expected);
        // Approved as a whole when not understood
        let odd = "530,dev01,127.0.0.1,22,key,x";
        assert_eq!(content(odd), json!({"device": "dev01", "smartrest": odd}));
    }

    pub fn received(name: &str, operation: Value) -> Operation {
        let input = json!({"version": 1, "device": "dev01", "name": name, "operation": operation});
        Operation::read(input.to_string().as_bytes()).unwrap()
    }

    pub fn smartrest(name: &str, line: &str) -> Operation {
        let input = json!({"version": 1, "device": "dev01", "name": name, "smartrest": line});
        Operation::read(input.to_string().as_bytes()).unwrap()
    }
}
