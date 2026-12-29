//! Detects obfuscated or attacker-driven shell commands.
//!
//! - Run without any action, it is an operation check of the Cumulocity mapper
//! - `watch` scores the execve events read from stdin
//! - `evaluate` and `tune` are offline tools, reading one command per line from stdin

mod event;
mod model;
mod operation;

use anyhow::bail;
use anyhow::Context;
use event::AuditParser;
use event::Event;
use model::Level;
use model::Model;
use model::Tuned;
use model::Verdict;
use operation::command_to_score;
use operation::Operation;
use serde::Deserialize;
use serde_json::json;
use serde_json::Value;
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

const USAGE: &str = "\
Usage: suspicious-command [--config DIR] [check|model|watch|evaluate|tune] [options]

  check
        Raises an alarm for a suspicious shell command, and refuses it if configured to.
        This is the default. The operation is read from stdin, as given by the mapper.
        Exits with 0 to accept it. Otherwise the last line of stderr tells why it is refused
  model
        Prints the version and the thresholds of the model in use
  watch [--format jsonl|audit] [--scope CGROUP | --all] [--publish]
        Scores the execve events read from stdin
  evaluate [--json] [--time]
        Prints a verdict for each line of stdin
  tune  [--json] [--fpr RATE]
        Proposes thresholds from the normal commands of a device, one per line of stdin
        With --json, each line is a JSON string, as needed by commands of several lines

  --config DIR   Directory of the configuration [default: /etc/suspicious-command].
                 The file model.bin replaces the built-in model, as soon as it is written
  --publish      Raise a thin-edge.io alarm and event, in addition to the log on stderr
  --topic TOPIC  Entity the alarm is raised for [default: te/device/main//]
";

// Given with its path, so an alert does not depend on the PATH of the service running the check
const TEDGE: &str = "/usr/bin/tedge";

/// The settings of the check, in `config.json`
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    /// The commands which are refused, and not only reported
    block: Block,
    /// The commands never reported, compared as a whole
    allow: Vec<String>,
    /// Only use a new model if it is signed, which is verified by `tedge verify`
    require_signed_model: bool,
    /// The path of the program `tedge`
    tedge: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            block: Block::default(),
            allow: Vec::new(),
            require_signed_model: false,
            // Given with its path, so the answer does not depend on the PATH of the service
            tedge: "/usr/bin/tedge".into(),
        }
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

    fn load_model(&self, dir: &Path) -> (Model, Option<anyhow::Error>) {
        Model::load(dir, self.require_signed_model.then_some(&self.tedge))
    }
}

/// The rest of a longer line is read as other lines
const MAX_LINE: u64 = 1024 * 1024;

#[derive(Default)]
struct Args {
    action: String,
    options: HashMap<String, String>,
}

impl Args {
    fn parse() -> anyhow::Result<Self> {
        let mut args = Args::default();
        let mut it = std::env::args_os()
            .skip(1)
            .map(|a| a.to_string_lossy().into_owned());
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--help" | "-h" => args.action = "help".to_string(),
                "--publish" | "--all" | "--time" | "--json" => {
                    args.options.insert(arg, String::new());
                }
                "--config" | "--format" | "--scope" | "--fpr" | "--topic" => {
                    let value = it
                        .next()
                        .with_context(|| format!("Missing value for {arg}"))?;
                    args.options.insert(arg, value);
                }
                action if args.action.is_empty() && !action.starts_with('-') => args.action = arg,
                _ => bail!("Unexpected argument: {arg}\n\n{USAGE}"),
            }
        }
        Ok(args)
    }

    fn has(&self, name: &str) -> bool {
        self.options.contains_key(name)
    }

    fn get<'a>(&'a self, name: &str, default: &'a str) -> &'a str {
        self.options.get(name).map_or(default, String::as_str)
    }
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
    let config_dir = PathBuf::from(args.get("--config", "/etc/suspicious-command"));
    match args.action.as_str() {
        "help" => {
            print!("{USAGE}");
            Ok(ExitCode::SUCCESS)
        }
        "" | "check" => check(&args, &config_dir),
        "model" => {
            let model = load_model(&config_dir)?;
            let tuned = Tuned {
                model: model.version,
                thresholds: model.thresholds,
            };
            println!("{}", serde_json::to_string(&tuned)?);
            Ok(ExitCode::SUCCESS)
        }
        "watch" => watch(&args, &config_dir),
        "evaluate" => evaluate(&args, &load_model(&config_dir)?),
        "tune" => tune(&args, &load_model(&config_dir)?),
        other => bail!("Unknown action: {other}\n\n{USAGE}"),
    }
}

/// The model the offline tools were asked to use, and no other one
fn load_model(config_dir: &Path) -> anyhow::Result<Model> {
    match Config::load(config_dir)?.load_model(config_dir) {
        (model, None) => Ok(model),
        (_, Some(problem)) => Err(problem),
    }
}

/// The model of the device, or the built-in one along with an alert if it cannot be used
fn load_model_or_built_in(
    args: &Args,
    config: &Config,
    config_dir: &Path,
    raise_alarm: bool,
) -> Model {
    let (model, problem) = config.load_model(config_dir);
    if let Some(problem) = problem {
        let version = &model.version;
        let text = format!("Suspicious commands are detected with model {version}: {problem:#}");
        eprintln!("{}", json!({ "alert": "model_not_used", "text": text }));
        if raise_alarm {
            publish(args, "model_not_used", "major", &text, json!({}));
        }
    }
    model
}

/// Detects the suspicious shell commands, and accepts all the other operations
fn check(args: &Args, config_dir: &Path) -> anyhow::Result<ExitCode> {
    let config = Config::load(config_dir)?;
    let block = config.block;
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
    let Some(command) = command_to_score(text) else {
        return Ok(ExitCode::SUCCESS);
    };
    if config.allow.iter().any(|allowed| allowed == command) {
        return Ok(ExitCode::SUCCESS);
    }
    let model = load_model_or_built_in(args, &config, config_dir, true);
    let verdict = model.evaluate(command);
    if verdict.level > Level::Normal {
        report(
            args,
            &model,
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

fn watch(args: &Args, config_dir: &Path) -> anyhow::Result<ExitCode> {
    let audit = match args.get("--format", "jsonl") {
        "jsonl" => false,
        "audit" => true,
        other => bail!("Unknown format: {other}"),
    };
    let scope = (!args.has("--all")).then(|| args.get("--scope", "tedge-agent"));
    let config = Config::load(config_dir)?;
    let mut watcher = Watcher {
        args,
        config_dir,
        model: load_model_or_built_in(args, &config, config_dir, args.has("--publish")),
        config,
        model_files: model_files(config_dir),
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
    config_dir: &'a Path,
    config: Config,
    model: Model,
    model_files: ModelFiles,
    processes: Processes<'a>,
    recent: VecDeque<(String, Instant)>,
}

impl Watcher<'_> {
    fn handle(&mut self, event: &Event) {
        if !self.processes.should_score(event) {
            return;
        }
        let text = event.text();
        let Some(command) = command_to_score(&text) else {
            return;
        };
        if self.config.allow.iter().any(|allowed| allowed == command) {
            return;
        }
        // A new model is used without any restart
        let files = model_files(self.config_dir);
        if files != self.model_files {
            self.model_files = files;
            self.model = load_model_or_built_in(
                self.args,
                &self.config,
                self.config_dir,
                self.args.has("--publish"),
            );
        }
        let verdict = self.model.evaluate(command);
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
        report(
            self.args,
            &self.model,
            &verdict,
            &source,
            self.args.has("--publish"),
        );
    }
}

/// When each file of the model was last modified, along with its size
type ModelFiles = [Option<(SystemTime, u64)>; 2];

fn model_files(config_dir: &Path) -> ModelFiles {
    ["model.bin", "thresholds.json"].map(|name| {
        // Loading the model tells about a file which cannot be read
        let file = std::fs::metadata(config_dir.join(name)).ok()?;
        Some((file.modified().ok()?, file.len()))
    })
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
        let guard =
            ["/usr/bin/suspicious-command", "/usr/bin/command-guard"].contains(&event.exe.as_str());
        let plugin = ["/usr/bin/tedge", "/usr/bin/tedge-shell-plugin"]
            .contains(&event.exe.as_str())
            && event
                .argv
                .first()
                .is_some_and(|a| a.ends_with("tedge-shell-plugin"));
        // The alerts published by this program are not scored either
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
fn report(args: &Args, model: &Model, verdict: &Verdict, source: &str, raise_alarm: bool) {
    eprintln!(
        "{}",
        json!({ "alert": "suspicious_command", "source": source, "model": model.version, "verdict": verdict })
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
    let details = json!({ "score": verdict.score, "model": model.version, "command": command });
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
        let Some(command) = command_to_score(line) else {
            return;
        };
        let start = Instant::now();
        let verdict = model.evaluate(command);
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
    let mut scores: HashMap<String, (bool, f64, String)> = HashMap::new();
    for_each_command(args, |line| {
        let Some(command) = command_to_score(line) else {
            return;
        };
        let v = model.evaluate(command);
        scores.insert(v.normalized, (v.is_long, v.score, line.to_string()));
    })?;
    let needed = (1.0 / fpr).ceil();
    let mut thresholds = model.thresholds;
    let mut is_tuned = false;
    for (long, kind, suspicious, high) in [
        (
            false,
            "short",
            &mut thresholds.suspicious,
            &mut thresholds.high,
        ),
        (
            true,
            "long",
            &mut thresholds.suspicious_long,
            &mut thresholds.high_long,
        ),
    ] {
        let mut scores: Vec<(f64, &str)> = scores
            .values()
            .filter(|(is_long, _, _)| *is_long == long)
            .map(|(_, score, command)| (*score, command.as_str()))
            .collect();
        scores.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        let count = scores.len();
        let accepted = (count as f64 * fpr) as usize;
        if accepted == 0 {
            eprintln!(
                "{count} different {kind} commands: {needed} are needed to tune their thresholds"
            );
            continue;
        }
        is_tuned = true;
        // Just above the first command which must not be reported.
        // Kept in a range which neither reports everything nor disables the detection.
        let limit = scores.get(accepted).map_or(0.5, |s| s.0) + 0.001;
        *suspicious = (limit.clamp(0.2, 0.95) * 1e4).round() / 1e4;
        *high = high.max(*suspicious);
        eprintln!("{count} different {kind} commands. Review those with the highest scores:");
        for (score, command) in scores.iter().take(accepted.max(10)) {
            eprintln!("  {score:.3} {command}");
        }
    }
    anyhow::ensure!(
        is_tuned,
        "At least {needed} different commands of the same kind are needed for a rate of {fpr}"
    );
    let tuned = Tuned {
        model: model.version.clone(),
        thresholds,
    };
    println!("{}", serde_json::to_string_pretty(&tuned)?);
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
        assert!(serde_json::from_str::<Config>(r#"{"block": "high"}"#).is_ok());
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
        let check = ["suspicious-command"];
        assert!(!processes.should_score(&event(2, 1, "/usr/bin/suspicious-command", &check)));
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
