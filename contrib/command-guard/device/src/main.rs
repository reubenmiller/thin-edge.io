//! Detects obfuscated or attacker-driven shell commands.
//!
//! - `command-guard-signature` and `command-guard-score` are operation checks of the Cumulocity
//!   mapper. Both are links to this program, which looks at the name it is run with.
//! - `approve` lets one operation through, which cannot carry a signature itself
//! - `watch` scores the execve events read from stdin
//! - `evaluate` and `tune` are offline tools, reading one command per line from stdin

mod approval;
mod event;
mod model;
mod operation;
mod signature;

use anyhow::bail;
use anyhow::Context;
use approval::approval_command;
use approval::digest_of;
use approval::is_operation_name;
use approval::Approvals;
use event::AuditParser;
use event::Event;
use model::Level;
use model::Model;
use model::Verdict;
use operation::Operation;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
use signature::allows;
use signature::without_signature;
use signature::Verifier;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::BufRead;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

const USAGE: &str = "\
Usage: command-guard [--model DIR] <signature|score|approve|watch|evaluate|tune> [options]

  signature
        Accepts the shell commands which are signed, and the other operations once approved.
        Same as running command-guard-signature
  score
        Raises an alarm for a suspicious shell command, and refuses it if configured to.
        Same as running command-guard-score
  approve OP CONTENT [--for SECONDS]
        Approves an operation, once and within 15 minutes by default.
        To be sent as a signed command, as told when the operation was refused
  watch [--format jsonl|audit] [--scope CGROUP | --all] [--publish]
        Scores the execve events read from stdin
  evaluate [--json] [--time]
        Prints a verdict for each line of stdin
  tune  [--json] [--fpr RATE]
        Proposes thresholds from the normal commands of a device, one per line of stdin
        With --json, each line is a JSON string, as needed by commands of several lines

The signature and score checks read an operation from stdin, as given by the mapper.
They exit with 0 to accept it. Otherwise the last line of stderr tells why it is refused.

  --model DIR    Directory of the model and of the configuration [default: /etc/command-guard]
  --state DIR    Where the signatures used and the approvals are recorded [default: /var/tedge/command-guard]
  --publish      Raise a thin-edge.io alarm and event, in addition to the log on stderr
  --topic TOPIC  Entity the alarm is raised for [default: te/device/main//]
";

// Given with its path, so an alert does not depend on the PATH of the service running the guard
const TEDGE: &str = "/usr/bin/tedge";

/// The settings of the checks, in `config.json`
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    /// The operations accepted without any signature nor approval
    accept: Vec<String>,
    /// The longest validity accepted for a signature, in seconds
    max_validity: MaxValidity,
    /// The commands refused by the score check
    block: Block,
}

#[derive(Deserialize)]
struct MaxValidity(u64);

impl Default for MaxValidity {
    fn default() -> Self {
        MaxValidity(3600)
    }
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Block {
    #[default]
    Never,
    Suspicious,
    High,
}

impl Block {
    fn refuses(self, level: Level) -> bool {
        match self {
            Block::Never => false,
            Block::Suspicious => level >= Level::Suspicious,
            Block::High => level >= Level::High,
        }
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

/// The rest of a longer line is read as other lines
const MAX_LINE: u64 = 1024 * 1024;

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
                "--publish" | "--all" | "--time" | "--json" => {
                    args.options.insert(arg, String::new());
                }
                // The value is taken as is, as a command may start with a dash
                "--model" | "--format" | "--scope" | "--fpr" | "--topic" | "--state" | "--for" => {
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

    fn has(&self, name: &str) -> bool {
        self.options.contains_key(name)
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
    let config_dir = PathBuf::from(args.get("--model", "/etc/command-guard"));
    match args.action.as_str() {
        "signature" => return check_signature(&args, config_dir),
        "score" => return check_score(&args, &config_dir),
        "approve" => return approve(&args),
        _ => {}
    }
    let model = Model::load(&config_dir)?;
    match args.action.as_str() {
        "watch" => watch(&args, &model),
        "evaluate" => evaluate(&args, &model),
        "tune" => tune(&args, &model),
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

/// Detects the suspicious shell commands, and accepts all the other operations
fn check_score(args: &Args, config_dir: &Path) -> anyhow::Result<ExitCode> {
    let block = Config::load(config_dir)?.block;
    let operation = Operation::read(std::io::stdin())?;
    if !operation.is_shell() {
        return Ok(ExitCode::SUCCESS);
    }
    let Some(text) = operation.command() else {
        // The device might still run it, for instance a text which is not a string
        let reason = "Suspicious command: its text cannot be read";
        eprintln!("{reason}");
        let text = format!("{reason} (sent to {})", operation.device);
        publish(args, "suspicious_command", "major", &text, json!({}));
        anyhow::ensure!(block == Block::Never, reason);
        return Ok(ExitCode::SUCCESS);
    };
    let command = without_signature(text);
    // The JSON of an approval looks like nothing the model knows, and is only read by `approve`
    if allows("command-guard approve *", command) {
        return Ok(ExitCode::SUCCESS);
    }
    let model = match Model::load(config_dir) {
        Ok(model) => model,
        // A check which only raises alarms must not prevent the device from being repaired
        Err(err) if block == Block::Never => {
            let text = format!("The commands are not scored: {err:#}");
            eprintln!("{}", json!({ "alert": "command_not_scored", "text": text }));
            publish(args, "command_not_scored", "major", &text, json!({}));
            return Ok(ExitCode::SUCCESS);
        }
        Err(err) => return Err(err),
    };
    let verdict = model.evaluate(command);
    if verdict.level > Level::Normal {
        report(
            args,
            &verdict,
            &format!("sent to {}", operation.device),
            true,
        );
    }
    anyhow::ensure!(
        !block.refuses(verdict.level),
        "Suspicious command: {}",
        verdict.reasons.join(", ")
    );
    Ok(ExitCode::SUCCESS)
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

fn watch(args: &Args, model: &Model) -> anyhow::Result<ExitCode> {
    let audit = match args.get("--format", "jsonl") {
        "jsonl" => false,
        "audit" => true,
        other => bail!("Unknown format: {other}"),
    };
    let scope = (!args.has("--all")).then(|| args.get("--scope", "tedge-agent"));
    let mut watcher = Watcher {
        args,
        model,
        processes: Processes::new(scope),
        recent: VecDeque::new(),
    };
    let mut parser = AuditParser::default();
    for_each_line(|line| {
        if audit {
            if let Some(event) = parser.push(line) {
                watcher.handle(&event);
            }
        } else {
            match serde_json::from_str(line) {
                Ok(event) => watcher.handle(&event),
                Err(err) => eprintln!("Ignoring an invalid event: {err}"),
            }
        }
    })?;
    parser.finish().for_each(|event| watcher.handle(&event));
    Ok(ExitCode::SUCCESS)
}

struct Watcher<'a> {
    args: &'a Args,
    model: &'a Model,
    processes: Processes<'a>,
    recent: VecDeque<(String, Instant)>,
}

impl Watcher<'_> {
    fn handle(&mut self, event: &Event) {
        if !self.processes.should_score(event) {
            return;
        }
        let verdict = self.model.evaluate(without_signature(&event.text()));
        if verdict.level == Level::Normal {
            return;
        }
        let user = match event.uid {
            Some(0) => "root",
            Some(_) => "user",
            None => "unknown",
        };
        let parent = proc_file(event.ppid, "comm").unwrap_or_else(|| "unknown".to_string());
        let source = format!(
            "execve uid:{user} parent:{} comm:{}",
            parent.trim(),
            event.comm
        );

        // A command run in a loop is reported once a minute
        let key = format!("{source} {}", verdict.normalized);
        self.recent
            .retain(|(_, at)| at.elapsed() < Duration::from_secs(60));
        if self.recent.iter().any(|(k, _)| *k == key) {
            return;
        }
        if self.recent.len() >= 256 {
            self.recent.pop_front();
        }
        self.recent.push_back((key, Instant::now()));
        report(self.args, &verdict, &source, self.args.has("--publish"));
    }
}

/// Tells which processes come from a command sent by the cloud
///
/// Either the parent is known to, or the process belongs to the cgroup of the agent.
/// The former works for a process which is already gone, the latter for one which has been
/// detached from its parent, e.g. with `setsid`.
struct Processes<'a> {
    scope: Option<&'a str>,
    known: HashMap<u32, bool>,
    order: VecDeque<u32>,
}

const MAX_PROCESSES: usize = 4096;

impl<'a> Processes<'a> {
    fn new(scope: Option<&'a str>) -> Self {
        Processes {
            scope,
            known: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn should_score(&mut self, event: &Event) -> bool {
        let parent = self.known.get(&event.ppid).copied();
        let in_scope = self.scope.is_none_or(|scope| {
            parent.is_some()
                || [event.pid, event.ppid]
                    .iter()
                    .any(|pid| proc_file(*pid, "cgroup").is_some_and(|c| c.contains(scope)))
        });
        if !in_scope {
            return false;
        }
        // The command is an argument of these processes, and is scored when the shell starts.
        // This relies on the path given by the kernel, as a process chooses its own name.
        let guard = event.exe == "/usr/bin/command-guard";
        let plugin = ["/usr/bin/tedge", "/usr/bin/tedge-shell-plugin"]
            .contains(&event.exe.as_str())
            && event
                .argv
                .first()
                .is_some_and(|a| a.ends_with("tedge-shell-plugin"));
        // The alerts published by the guard are not scored either
        let score_children = !guard && parent.unwrap_or(true);
        if self.known.insert(event.pid, score_children).is_none() {
            self.order.push_back(event.pid);
            if self.order.len() > MAX_PROCESSES {
                if let Some(oldest) = self.order.pop_front() {
                    self.known.remove(&oldest);
                }
            }
        }
        score_children && !plugin
    }
}

fn proc_file(pid: u32, name: &str) -> Option<String> {
    // The process is often gone already, which is not an error
    std::fs::read_to_string(format!("/proc/{pid}/{name}")).ok()
}

/// Logs an alert, and raises it as an alarm if asked to
///
/// The log is the alert to rely on: the alarm goes to the tenant the attacker may control.
fn report(args: &Args, verdict: &Verdict, source: &str, raise_alarm: bool) {
    eprintln!(
        "{}",
        json!({ "alert": "suspicious_command", "source": source, "verdict": verdict })
    );
    let severity = if verdict.level == Level::High {
        "critical"
    } else {
        "major"
    };
    if !raise_alarm {
        return;
    }
    let command: String = verdict.normalized.chars().take(512).collect();
    let reasons = verdict.reasons.join(", ");
    let text = format!("Suspicious command ({source}): {reasons}\nCommand: {command}");
    let details = json!({ "score": verdict.score, "command": command });
    publish(args, "suspicious_command", severity, &text, details);
}

/// Raises an event of the given type, and an alarm of the type `<type>_<severity>`
///
/// Cumulocity keeps the text of the first alarm of a type until it is cleared, and only counts
/// the next ones. So the alarm says where to find the others, and there is one for each severity.
fn publish(args: &Args, event_type: &str, severity: &str, text: &str, details: Value) {
    let topic = args.get("--topic", "te/device/main//");
    let mut event = details;
    event["text"] = json!(text);
    event["severity"] = json!(severity);
    let mut alarm = event.clone();
    alarm["text"] = json!(format!(
        "{text}\nThis is the first occurrence. All of them are in the events of type {event_type}"
    ));
    let event_topic = format!("{topic}/e/{event_type}");
    let alarm_topic = format!("{topic}/a/{event_type}_{severity}");
    for (topic, payload, retain) in [(event_topic, event, false), (alarm_topic, alarm, true)] {
        let mut command = Command::new(TEDGE);
        command.args(["mqtt", "pub", "-q", "2"]);
        if retain {
            command.arg("-r");
        }
        command.args([&topic, &payload.to_string()]);
        if let Err(err) = run_for(command, Duration::from_secs(5)) {
            eprintln!("Error: Failed to publish the alert: {err:#}");
        }
    }
}

/// Runs a command, which is killed when it takes too long
fn run_for(mut command: Command, timeout: Duration) -> anyhow::Result<()> {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::null()).spawn()?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(status.success(), "{status}");
            return Ok(());
        }
        if start.elapsed() > timeout {
            child.kill()?;
            child.wait()?;
            bail!("Timed out");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn evaluate(args: &Args, model: &Model) -> anyhow::Result<ExitCode> {
    let mut times = Vec::new();
    for_each_command(args, |line| {
        let start = Instant::now();
        let verdict = model.evaluate(without_signature(line));
        times.push(start.elapsed());
        println!("{}", json!({ "command": line, "verdict": verdict }));
    })?;
    times.sort_unstable();
    if let (true, Some(max)) = (args.has("--time"), times.last()) {
        let at = |q: usize| times[(times.len() - 1) * q / 100];
        eprintln!(
            "{} commands, p50 {:?}, p99 {:?}, max {max:?}",
            times.len(),
            at(50),
            at(99)
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn tune(args: &Args, model: &Model) -> anyhow::Result<ExitCode> {
    let fpr: f64 = args.get("--fpr", "0.01").parse().context("Invalid --fpr")?;
    anyhow::ensure!((0.0..1.0).contains(&fpr), "--fpr must be between 0 and 1");
    // Commands which only differ by a volatile value count once
    let mut scores: HashMap<String, (f64, String)> = HashMap::new();
    for_each_command(args, |line| {
        let v = model.evaluate(without_signature(line));
        scores.insert(v.normalized, (v.score, line.to_string()));
    })?;
    let mut scores: Vec<(f64, String)> = scores.into_values().collect();
    scores.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    anyhow::ensure!(
        scores.len() as f64 * fpr >= 1.0,
        "At least {:.0} different commands are needed for a rate of {fpr}, got {}",
        (1.0 / fpr).ceil(),
        scores.len()
    );
    let accepted = (scores.len() as f64 * fpr) as usize;
    let mut thresholds = model.thresholds.clone();
    // Just above the first command which must not be reported.
    // Kept in a range which neither reports everything nor disables the detection.
    let limit = scores.get(accepted).map_or(0.5, |s| s.0) + 0.001;
    thresholds.suspicious = (limit.clamp(0.2, 0.95) * 1e4).round() / 1e4;
    thresholds.suspicious_if_novel = thresholds
        .suspicious_if_novel
        .max(thresholds.suspicious / 2.0);
    thresholds.high = thresholds.high.max(thresholds.suspicious);
    eprintln!(
        "{} different commands. Review those with the highest scores:",
        scores.len()
    );
    for (score, command) in scores.iter().take(accepted.max(10)) {
        eprintln!("  {score:.3} {command}");
    }
    println!("{}", serde_json::to_string_pretty(&thresholds)?);
    Ok(ExitCode::SUCCESS)
}

fn for_each_command(args: &Args, mut f: impl FnMut(&str)) -> anyhow::Result<()> {
    let json = args.has("--json");
    for_each_line(|line| {
        if !json {
            return f(line);
        }
        match serde_json::from_str::<String>(line) {
            Ok(command) => f(&command),
            Err(err) => eprintln!("Ignoring an invalid JSON string: {err}"),
        }
    })
}

/// Reads the lines of stdin with a bounded amount of memory
fn for_each_line(mut f: impl FnMut(&str)) -> anyhow::Result<()> {
    let mut input = std::io::stdin().lock();
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        if input
            .by_ref()
            .take(MAX_LINE)
            .read_until(b'\n', &mut buffer)?
            == 0
        {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&buffer);
        let line = line.trim_end_matches(['\n', '\r']);
        if !line.is_empty() {
            f(line);
        }
    }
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
    fn only_the_configured_levels_are_refused() {
        let refused = |block: Block| {
            [Level::Normal, Level::Suspicious, Level::High].map(|level| block.refuses(level))
        };
        assert_eq!(refused(Block::Never), [false, false, false]);
        assert_eq!(refused(Block::Suspicious), [false, true, true]);
        assert_eq!(refused(Block::High), [false, false, true]);
    }

    #[test]
    fn a_mistyped_setting_is_an_error() {
        assert!(serde_json::from_str::<Config>(r#"{"blocks": "high"}"#).is_err());
        let config: Config = serde_json::from_str(r#"{"block": "high"}"#).unwrap();
        assert_eq!(config.max_validity.0, 3600);
    }

    #[test]
    fn follows_the_children_of_a_known_process() {
        let mut processes = Processes::new(Some("no-such-cgroup"));
        assert!(!processes.should_score(&event(900_001, 900_000, "/bin/ls", &["ls"])));
        processes.known.insert(900_000, true);
        assert!(processes.should_score(&event(900_001, 900_000, "/bin/sh", &["sh", "-c", "id"])));
        assert!(processes.should_score(&event(900_002, 900_001, "/bin/id", &["id"])));
    }

    #[test]
    fn scores_the_shell_and_not_the_plugin_starting_it() {
        let mut processes = Processes::new(None);
        let plugin = ["tedge-shell-plugin", "execute", "--command", "id"];
        assert!(!processes.should_score(&event(2, 1, "/usr/bin/tedge", &plugin)));
        assert!(processes.should_score(&event(3, 2, "/bin/sh", &["sh", "-c", "id"])));
        // Another program with the same name
        assert!(processes.should_score(&event(4, 1, "/tmp/tedge-shell-plugin", &plugin)));
    }

    #[test]
    fn does_not_report_its_own_alerts() {
        let mut processes = Processes::new(None);
        let check = ["command-guard-score"];
        assert!(!processes.should_score(&event(2, 1, "/usr/bin/command-guard", &check)));
        assert!(!processes.should_score(&event(3, 2, "/usr/bin/tedge", &["tedge", "mqtt", "pub"])));
    }

    fn event(pid: u32, ppid: u32, exe: &str, argv: &[&str]) -> Event {
        Event {
            pid,
            ppid,
            exe: exe.to_string(),
            argv: argv.iter().map(|a| a.to_string()).collect(),
            ..Event::default()
        }
    }
}
