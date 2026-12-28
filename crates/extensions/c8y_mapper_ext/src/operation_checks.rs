//! The programs asked to accept the Cumulocity operations before the mapper acts on them
//!
//! An operation is accepted only if every check of [`OperationChecksConfig`] exits with 0.
//! Whatever prevents a check from answering refuses the operation: this protects the device
//! from an attacker with access to Cumulocity, so a broken check must not disable the protection.
//!
//! The checks run in a task of their own, so a slow one does not delay the telemetry.
//! The operations are checked one at a time, so they are started in the order they were received.

use c8y_api::json_c8y_deserializer::C8yOperation;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use serde_json::json;
use std::borrow::Cow;
use std::process::ExitStatus;
use std::process::Stdio;
use std::time::Duration;
use tedge_mqtt_ext::MqttMessage;
use tedge_utils::signals::terminate_process_group;
use tedge_utils::signals::Signal;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::info;

/// The version of the JSON object given to the checks
const CONTRACT_VERSION: u32 = 1;

const DEFAULT_CHECKS_DIR: &str = "/usr/share/tedge/operation-checks";

#[derive(Debug, Clone)]
pub struct OperationChecksConfig {
    /// The directory of the executables, which only root should be able to modify
    pub dir: Utf8PathBuf,
    /// The names of the executables. The operations are not checked if empty.
    pub checks: Vec<String>,
    /// How long each check is given to answer
    pub timeout: Duration,
}

impl Default for OperationChecksConfig {
    fn default() -> Self {
        OperationChecksConfig {
            dir: DEFAULT_CHECKS_DIR.into(),
            checks: vec![],
            timeout: Duration::from_secs(30),
        }
    }
}

/// An operation received from Cumulocity, on which the mapper has not acted yet
#[derive(Debug)]
pub enum ReceivedOperation {
    /// An operation received as JSON, alone in its message
    Json {
        operation: C8yOperation,
        message: MqttMessage,
    },
    /// An operation of the main device received as a SmartREST line
    SmartRest { device_xid: String, line: String },
}

impl ReceivedOperation {
    /// The external id of the device or service the operation is sent to
    pub fn target_xid(&self) -> &str {
        match self {
            ReceivedOperation::Json { operation, .. } => &operation.external_source.external_id,
            ReceivedOperation::SmartRest { device_xid, .. } => device_xid,
        }
    }

    /// The id of the operation, which SmartREST does not provide
    pub fn id(&self) -> Option<&str> {
        match self {
            ReceivedOperation::Json { operation, .. } => Some(&operation.op_id),
            ReceivedOperation::SmartRest { .. } => None,
        }
    }

    /// The operation as received from Cumulocity
    pub fn content(&self) -> Cow<'_, str> {
        match self {
            ReceivedOperation::Json { message, .. } => {
                String::from_utf8_lossy(message.payload_bytes())
            }
            ReceivedOperation::SmartRest { line, .. } => line.into(),
        }
    }

    /// The JSON object given to the checks on their standard input
    fn to_check_input(&self, name: &str) -> Result<Vec<u8>, serde_json::Error> {
        let mut input = json!({
            "version": CONTRACT_VERSION,
            "device": self.target_xid(),
            "name": name,
        });
        match self {
            ReceivedOperation::Json { message, .. } => {
                input["operation"] = serde_json::from_slice(message.payload_bytes())?;
            }
            ReceivedOperation::SmartRest { line, .. } => {
                input["smartrest"] = line.as_str().into();
            }
        }
        serde_json::to_vec(&input)
    }
}

/// An operation with the answer of the checks
#[derive(Debug)]
pub struct CheckedOperation {
    pub operation: ReceivedOperation,
    pub name: String,
    /// The reason of the refusal, if the operation is refused
    pub result: Result<(), String>,
}

/// Runs the checks in the background
pub(crate) struct OperationChecker {
    /// Unbounded, as the mapper would stop forwarding telemetry while waiting for a free slot
    received: mpsc::UnboundedSender<(ReceivedOperation, String)>,
    checked: mpsc::UnboundedReceiver<CheckedOperation>,
}

impl OperationChecker {
    /// Spawns the task running the checks, or returns `None` if there is none to run
    pub fn spawn(config: OperationChecksConfig) -> Option<Self> {
        if config.checks.is_empty() {
            return None;
        }

        let (received, mut to_check) = mpsc::unbounded_channel::<(ReceivedOperation, String)>();
        let (output, checked) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some((operation, name)) = to_check.recv().await {
                let result = config.check(&operation, &name).await;
                let checked = CheckedOperation {
                    operation,
                    name,
                    result,
                };
                if output.send(checked).is_err() {
                    // The mapper is stopped.
                    // The operations left are still pending in Cumulocity, which sends them again.
                    return;
                }
            }
        });
        Some(OperationChecker { received, checked })
    }

    /// Queues an operation, giving it back if the task running the checks is gone
    pub fn check(
        &self,
        operation: ReceivedOperation,
        name: String,
    ) -> Result<(), ReceivedOperation> {
        self.received
            .send((operation, name))
            .map_err(|mpsc::error::SendError((operation, _))| operation)
    }

    /// Waits for the next checked operation, in the order they were queued
    pub async fn next(&mut self) -> CheckedOperation {
        match self.checked.recv().await {
            Some(checked) => checked,
            // The task running the checks is gone, so `check` now refuses all the operations
            None => std::future::pending().await,
        }
    }
}

impl OperationChecksConfig {
    /// The checks as configured by the user, installed in the default directory
    pub fn new(checks: &[String], timeout: Duration) -> Self {
        OperationChecksConfig {
            checks: checks
                .iter()
                .map(|check| check.trim().to_owned())
                // `tedge config set` stores an empty value as a list of one empty name
                .filter(|check| !check.is_empty())
                .collect(),
            timeout,
            ..OperationChecksConfig::default()
        }
    }

    /// Runs the checks one after the other, up to the first which refuses the operation
    async fn check(&self, operation: &ReceivedOperation, name: &str) -> Result<(), String> {
        let input = operation
            .to_check_input(name)
            .map_err(|err| format!("The operation cannot be checked: {err}"))?;
        for check in &self.checks {
            self.run(check, &input).await?;
        }
        Ok(())
    }

    async fn run(&self, check: &str, input: &[u8]) -> Result<(), String> {
        if check.contains('/') {
            return Err(format!(
                "Invalid operation check '{check}': expected the name of a program in {}",
                self.dir
            ));
        }
        let (status, stderr) = run_with_input(&self.dir.join(check), input, self.timeout)
            .await
            .map_err(|err| format!("Operation check '{check}' failed: {err}"))?;

        for line in stderr.lines() {
            info!("Operation check '{check}': {line}");
        }
        if status.success() {
            return Ok(());
        }
        let reason = stderr.lines().map(str::trim).rfind(|line| !line.is_empty());
        Err(match reason {
            Some(reason) => reason.to_owned(),
            None => format!("Refused by operation check '{check}' ({status})"),
        })
    }
}

/// Runs a program, returning its exit status and what it wrote on its standard error
async fn run_with_input(
    program: &Utf8Path,
    input: &[u8],
    timeout: Duration,
) -> Result<(ExitStatus, String), std::io::Error> {
    let mut child = Command::new(program)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|err| std::io::Error::new(err.kind(), format!("cannot run {program}: {err}")))?;
    let pid = child.id();
    let mut stdin = child.stdin.take().expect("stdin is piped");

    // The input is written while the output is read, as either could fill its pipe
    let output = async {
        let write = async {
            // A program can answer without reading its input, which closes the pipe.
            // Only its exit status matters.
            let _ = stdin.write_all(input).await;
            drop(stdin);
        };
        let ((), output) = tokio::join!(write, child.wait_with_output());
        output
    };
    tokio::pin!(output);
    match tokio::time::timeout(timeout, &mut output).await {
        Ok(output) => {
            let output = output?;
            let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            Ok((output.status, stderr))
        }
        Err(_) => {
            if let Some(pid) = pid {
                // Includes the processes started by the program
                terminate_process_group(pid, Signal::SIGKILL);
            }
            Err(std::io::Error::other(format!(
                "no answer within {timeout:?}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::none(&[], &[])]
    #[case::set_to_an_empty_value(&[""], &[])]
    #[case::separated_by_a_comma_and_a_space(&["signature", " score"], &["signature", "score"])]
    fn check_names_are_read_from_the_configuration(
        #[case] configured: &[&str],
        #[case] expected: &[&str],
    ) {
        let configured: Vec<String> = configured.iter().map(|name| name.to_string()).collect();

        let config = OperationChecksConfig::new(&configured, Duration::from_secs(1));

        assert_eq!(config.checks, expected);
    }
}
