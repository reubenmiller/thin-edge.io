//! Only accepts the operations sent by somebody allowed to, whoever controls the cloud.
//!
//! - `command-guard-signature` is an operation check of the Cumulocity mapper.
//!   It is a link to this program, which looks at the name it is run with.
//! - `approve` lets one operation through, which cannot carry a signature itself

mod approval;
mod operation;
mod signature;

use anyhow::bail;
use anyhow::Context;
use approval::approval_command;
use approval::digest_of;
use approval::is_operation_name;
use approval::Approvals;
use operation::Operation;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use signature::Verifier;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const USAGE: &str = "\
Usage: command-guard <signature|approve> [options]

  signature
        Accepts the shell commands which are signed, and the other operations once approved.
        Same as running command-guard-signature. The operation is read from stdin,
        as given by the mapper. Exits with 0 to accept it.
        Otherwise the last line of stderr tells why it is refused
  approve OP CONTENT [--for SECONDS]
        Approves an operation, once and within 15 minutes by default.
        To be sent as a signed command, as told when the operation was refused

  --config DIR   Directory of the configuration [default: /etc/command-guard]
  --state DIR    Where the signatures used and the approvals are recorded [default: /var/tedge/command-guard]
";

/// The settings of the check, in `config.json`
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    /// The operations accepted without any signature nor approval
    accept: Vec<String>,
    /// The longest validity accepted for a signature, in seconds
    max_validity: MaxValidity,
}

#[derive(Deserialize)]
struct MaxValidity(u64);

impl Default for MaxValidity {
    fn default() -> Self {
        MaxValidity(3600)
    }
}

impl Config {
    fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join("config.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("Invalid configuration '{}'", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("Failed to read '{}'", path.display())),
        }
    }
}

struct Args {
    action: String,
    values: Vec<String>,
    options: HashMap<String, String>,
}

impl Args {
    fn parse() -> anyhow::Result<Self> {
        let mut args = Args {
            action: action_of_program(),
            values: Vec::new(),
            options: HashMap::new(),
        };
        let mut it = std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned());
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--help" | "-h" => args.action = "help".to_string(),
                // The value is taken as is, as a command may start with a dash
                "--config" | "--state" | "--for" => {
                    let value = it
                        .next()
                        .with_context(|| format!("Missing value for {arg}"))?;
                    args.options.insert(arg, value);
                }
                action if args.action.is_empty() && !action.starts_with('-') => args.action = arg,
                _ if args.action == "approve" && !arg.starts_with("--") => args.values.push(arg),
                _ => bail!("Unexpected argument: {arg}\n\n{USAGE}"),
            }
        }
        Ok(args)
    }

    fn state_dir(&self) -> PathBuf {
        PathBuf::from(self.get("--state", "/var/tedge/command-guard"))
    }

    fn get<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.options.get(name).map_or(default, String::as_str)
    }
}

/// The action given by the name of a link to this program, or an empty one
fn action_of_program() -> String {
    let program = std::env::args_os().next().unwrap_or_default();
    Path::new(&program)
        .file_name()
        .and_then(|name| name.to_str()?.strip_prefix("command-guard-"))
        .unwrap_or_default()
        .to_string()
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            // The last line of stderr is the reason of the refusal of an operation
            eprintln!("{}", format!("{err:#}").replace('\n', " "));
            ExitCode::from(1)
        }
    }
}

fn run() -> anyhow::Result<ExitCode> {
    let args = Args::parse()?;
    if args.action == "help" {
        print!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    let config_dir = PathBuf::from(args.get("--config", "/etc/command-guard"));
    match args.action.as_str() {
        "signature" => check_signature(&args, config_dir),
        "approve" => approve(&args),
        _ => bail!("Missing or unknown action\n\n{USAGE}"),
    }
}

/// The operation check to rely on: what it accepts has been signed by somebody allowed to
fn check_signature(args: &Args, config_dir: PathBuf) -> anyhow::Result<ExitCode> {
    let config = Config::load(&config_dir)?;
    let operation = Operation::read(std::io::stdin())?;
    let (name, device) = (&operation.name, &operation.device);
    if config.accept.contains(name) {
        return Ok(ExitCode::SUCCESS);
    }

    if let Some(text) = operation.command() {
        let verifier = Verifier {
            config_dir,
            state_dir: args.state_dir(),
            device: device.clone(),
            max_validity: config.max_validity.0,
        };
        let signed = verifier.verify(text, now()?)?;
        let (role, command) = (signed.role, signed.command);
        let log =
            json!({ "signature": "valid", "device": device, "role": role, "command": command });
        eprintln!("{log}");
        return Ok(ExitCode::SUCCESS);
    }

    let content = operation.content();
    let digest = digest_of(name, &content);
    let approvals = Approvals {
        state_dir: args.state_dir(),
    };
    if approvals.take(name, &digest, now()?)? {
        let log =
            json!({ "approval": "used", "device": device, "operation": name, "digest": digest });
        eprintln!("{log}");
        return Ok(ExitCode::SUCCESS);
    }
    anyhow::ensure!(
        is_operation_name(name),
        "An operation with such a name cannot be approved"
    );
    bail!(approval_reason(&approval_command(name, &content)))
}

/// Tells how to approve an operation, in the reason of its refusal
fn approval_reason(command: &str) -> String {
    let reason = format!(
        "Not approved. To accept it once, check the content of this command, \
         send it signed to the main device, then send the operation again: {command}"
    );
    // The mapper cuts the failure reason of an operation at 500 bytes, but not the text of the event
    if reason.len() <= 480 {
        reason
    } else {
        format!(
            "Not approved. To accept it once, check the content of the command given in full \
             in the event of type operation_refused, send it signed to the main device, \
             then send the operation again: {command}"
        )
    }
}

fn approve(args: &Args) -> anyhow::Result<ExitCode> {
    let [operation, content] = args.values.as_slice() else {
        bail!("Expected an operation and its content\n\n{USAGE}");
    };
    let validity: u64 = args.get("--for", "900").parse().context("Invalid --for")?;
    anyhow::ensure!(
        (1..=86400).contains(&validity),
        "--for must be at most a day"
    );
    let approvals = Approvals {
        state_dir: args.state_dir(),
    };
    let content: Value = serde_json::from_str(content).context("Invalid content")?;
    approvals.approve(
        operation,
        &digest_of(operation, &content),
        now()? + validity,
    )?;
    println!("Approved one {operation} for {validity} seconds");
    Ok(ExitCode::SUCCESS)
}

fn now() -> anyhow::Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reason_which_would_be_cut_tells_where_to_find_the_whole_command() {
        assert!(!approval_reason("short").contains("operation_refused"));
        let long = "x".repeat(500);
        let reason = approval_reason(&long);
        assert!(reason.contains("operation_refused") && reason.ends_with(&long));
    }

    #[test]
    fn a_mistyped_setting_is_an_error() {
        assert!(serde_json::from_str::<Config>(r#"{"acept": []}"#).is_err());
        let config: Config = serde_json::from_str(r#"{"accept": []}"#).unwrap();
        assert_eq!(config.max_validity.0, 3600);
    }
}
