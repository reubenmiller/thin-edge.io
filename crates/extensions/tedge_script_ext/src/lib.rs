pub use shell_words::ParseError;
use std::process::Output;
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tedge_actors::Concurrent;
use tedge_actors::Server;
use tedge_actors::ServerActorBuilder;
use tedge_actors::ServerConfig;

#[derive(Clone)]
pub struct ScriptActor;

#[derive(Debug, Eq, PartialEq)]
pub struct Execute {
    pub command: String,
    pub args: Vec<String>,
    pub timeouts: Option<(Duration, Duration)>,
}

impl Execute {
    /// A new command with its arguments
    pub fn new(command: String, args: Vec<String>) -> Self {
        Execute {
            command,
            args,
            timeouts: None,
        }
    }

    /// Parse the command line into a program and its arguments
    pub fn try_new(command_line: &str) -> Result<Self, ParseError> {
        let mut args = tedge_utils::plugins::split_command_line(command_line)?;
        if args.is_empty() {
            Err(ParseError)
        } else {
            let command = args.remove(0);
            Ok(Execute::new(command, args))
        }
    }

    /// Give the process a graceful timeout to run, timeout after which a SIGTERM is sent
    pub fn with_graceful_timeout(self, graceful_timeout: Duration) -> Self {
        let timeouts = match self.timeouts {
            None => (graceful_timeout, Duration::from_secs(5)),
            Some((_, forceful_timeout)) => (graceful_timeout, forceful_timeout),
        };
        Self {
            timeouts: Some(timeouts),
            ..self
        }
    }

    /// Give the process an extra forceful timeout to exit on SIGTERM, timeout after which a SIGKILL is sent
    pub fn with_forceful_timeout_extension(self, forceful_timeout: Duration) -> Self {
        let timeouts = match self.timeouts {
            None => (Duration::from_secs(15), forceful_timeout),
            Some((graceful_timeout, _)) => (graceful_timeout, forceful_timeout),
        };
        Self {
            timeouts: Some(timeouts),
            ..self
        }
    }
}

#[async_trait::async_trait]
impl Server for ScriptActor {
    type Request = Execute;
    type Response = std::io::Result<Output>;

    fn name(&self) -> &str {
        "Script"
    }

    async fn handle(&mut self, message: Self::Request) -> Self::Response {
        let mut command = new_command(&message.command);
        command
            .args(message.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Start the script in its own process group,
        // so all the processes it starts can be killed on timeout
        #[cfg(unix)]
        command.process_group(0);
        let child = command.spawn()?;

        match (child.id(), message.timeouts) {
            (_, None) | (None, _) => child.wait_with_output().await,
            (Some(pid), Some((graceful_timeout, forceful_timeout))) => {
                let killed = AtomicBool::new(false);
                tokio::select! {
                    response = child.wait_with_output() => response.map(|output| {
                        if killed.load(Ordering::SeqCst) {
                            mark_as_killed(output)
                        } else {
                            output
                        }
                    }),
                    not_killed = kill_on_timeout(pid, graceful_timeout, forceful_timeout, &killed) => Err(not_killed),
                }
            }
        }
    }
}

/// The commands built into the `tedge` executable, run as `tedge run <command>` on Windows
///
/// On Linux, the packages install a symbolic link to `tedge` for each of them,
/// so a workflow script such as `tedge-shell-plugin collect` finds them on the `PATH`.
/// Windows has no such links, the components being run as `tedge.exe run <component>`.
const TEDGE_BUILTIN_COMMANDS: [&str; 7] = [
    "tedge-agent",
    "tedge-mapper",
    "tedge-write",
    "tedge-shell-plugin",
    "tedge-file-log-plugin",
    "tedge-file-config-plugin",
    "tedge-flows-plugin",
];

/// The process running `program`
///
/// On Windows, a command built into `tedge` is run by the current `tedge.exe`,
/// when this process is `tedge.exe`, as is the agent,
/// and a script is run by its interpreter.
fn new_command(program: &str) -> tokio::process::Command {
    if cfg!(windows) && TEDGE_BUILTIN_COMMANDS.contains(&program) {
        if let Some(tedge) = std::env::current_exe().ok().filter(|exe| {
            exe.file_stem()
                .is_some_and(|stem| stem.eq_ignore_ascii_case("tedge"))
        }) {
            let mut command = tokio::process::Command::new(tedge);
            command.arg("run").arg(program);
            return command;
        }
    }
    tedge_utils::plugins::script_command(program).into()
}

/// On Unix, a process killed by a signal is reported with this signal: nothing to change
#[cfg(unix)]
fn mark_as_killed(output: Output) -> Output {
    output
}

/// On Windows, a process killed with `taskkill /F` exits with code 1, as for a failure.
/// It is reported with [`tedge_utils::signals::WINDOWS_TERMINATED_EXIT_CODE`] instead.
#[cfg(windows)]
fn mark_as_killed(output: Output) -> Output {
    use std::os::windows::process::ExitStatusExt;
    Output {
        status: std::process::ExitStatus::from_raw(
            tedge_utils::signals::WINDOWS_TERMINATED_EXIT_CODE,
        ),
        ..output
    }
}

#[cfg(unix)]
async fn kill_on_timeout(
    pid: u32,
    graceful_timeout: Duration,
    forceful_timeout: Duration,
    killed: &AtomicBool,
) -> std::io::Error {
    let process_group = nix::unistd::Pid::from_raw(pid as nix::libc::pid_t);

    tokio::time::sleep(graceful_timeout).await;
    killed.store(true, Ordering::SeqCst);
    let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::SIGTERM);

    tokio::time::sleep(forceful_timeout).await;
    let _ = nix::sys::signal::killpg(process_group, nix::sys::signal::SIGKILL);

    tokio::time::sleep(Duration::from_secs(1)).await;
    std::io::Error::other("failed to kill the process after timeout")
}

/// Kill the process tree on timeout.
///
/// Windows has no SIGTERM: on the graceful timeout, `taskkill /T` asks the processes to close,
/// which is only possible for GUI applications: console processes are then terminated forcefully.
/// On the forceful timeout, `taskkill /T /F` terminates whatever is left of the process tree.
#[cfg(windows)]
async fn kill_on_timeout(
    pid: u32,
    graceful_timeout: Duration,
    forceful_timeout: Duration,
    killed: &AtomicBool,
) -> std::io::Error {
    tokio::time::sleep(graceful_timeout).await;
    killed.store(true, Ordering::SeqCst);
    if !taskkill(pid, false).await {
        taskkill(pid, true).await;
    }

    tokio::time::sleep(forceful_timeout).await;
    taskkill(pid, true).await;

    tokio::time::sleep(Duration::from_secs(1)).await;
    std::io::Error::other("failed to kill the process after timeout")
}

/// Returns true if `taskkill` terminated the process tree
#[cfg(windows)]
async fn taskkill(pid: u32, force: bool) -> bool {
    let mut command = tokio::process::Command::new("taskkill");
    command.arg("/T");
    if force {
        command.arg("/F");
    }
    command
        .arg("/PID")
        .arg(pid.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().await.is_ok_and(|status| status.success())
}

impl ScriptActor {
    pub fn builder() -> ServerActorBuilder<ScriptActor, Concurrent> {
        ServerActorBuilder::new(ScriptActor, &ServerConfig::default(), Concurrent)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;
    use tedge_actors::ClientMessageBox;

    use super::*;

    #[test]
    fn test_parsing() {
        assert_eq!(
            Execute::try_new(r#"python -c "print('Hello world!')""#),
            Ok(Execute {
                command: "python".to_string(),
                args: vec!["-c".to_string(), "print('Hello world!')".to_string()],
                timeouts: None,
            })
        )
    }

    #[tokio::test]
    #[cfg_attr(not(unix), ignore = "echo on Windows uses a different path")]
    async fn script() {
        use std::process::Output;
        let mut handle = spawn_script_actor();
        let output: Output = handle
            .await_response(Execute {
                command: "echo".to_owned(),
                args: vec!["A message".to_owned()],
                timeouts: None,
            })
            .await
            .unwrap()
            .unwrap();

        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap(), "A message\n");
        assert_eq!(String::from_utf8(output.stderr).unwrap(), "");
    }

    #[tokio::test]
    #[cfg_attr(not(unix), ignore = "cat is not available on Windows")]
    async fn script_stdin_is_closed() {
        let mut actor = spawn_script_actor();
        let command = Execute::try_new("cat").unwrap();
        let output = tokio::time::timeout(Duration::from_secs(1), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert!(output.status.success());
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    #[tokio::test]
    #[cfg_attr(not(unix), ignore = "echo shell syntax differs on Windows")]
    async fn script_is_given_enough_time() {
        let mut actor = spawn_script_actor();
        let command = Execute::try_new("echo hello world")
            .unwrap()
            .with_graceful_timeout(Duration::from_secs(1));
        let output = tokio::time::timeout(Duration::from_secs(5), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert!(output.status.success());
        assert_eq!(output.status.code(), Some(0));

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(output.status.signal(), None);
        }

        assert_eq!(String::from_utf8(output.stdout).unwrap(), "hello world\n");
    }

    #[tokio::test]
    #[cfg_attr(not(unix), ignore = "SIGTERM graceful kill is unix-only")]
    async fn script_is_gracefully_killed() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let mut actor = spawn_script_actor();
            let command = Execute::try_new("sleep 10")
                .unwrap()
                .with_graceful_timeout(Duration::from_secs(1));
            let output =
                tokio::time::timeout(Duration::from_secs(5), actor.await_response(command))
                    .await
                    .expect("execution timeout")
                    .expect("result send error")
                    .expect("execution error");

            assert!(!output.status.success());
            assert!(output.status.code().is_none());
            assert_eq!(output.status.signal(), Some(15));
        }
    }

    #[tokio::test]
    #[cfg_attr(not(unix), ignore = "SIGKILL forceful kill is unix-only")]
    async fn script_is_forcefully_killed() {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let mut actor = spawn_script_actor();
            let command_line = r#"/usr/bin/env bash -c "trap 'echo ignore SIGTERM' SIGTERM; while true; do sleep 1; done""#;
            let command = Execute::try_new(command_line)
                .unwrap()
                .with_graceful_timeout(Duration::from_secs(1))
                .with_forceful_timeout_extension(Duration::from_secs(1));
            let output =
                tokio::time::timeout(Duration::from_secs(5), actor.await_response(command))
                    .await
                    .expect("execution timeout")
                    .expect("result send error")
                    .expect("execution error");

            assert!(!output.status.success());
            assert!(output.status.code().is_none());
            assert_eq!(output.status.signal(), Some(9));
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn processes_started_by_the_script_are_killed_on_timeout() {
        use std::os::unix::process::ExitStatusExt;
        let mut actor = spawn_script_actor();
        // The shell prints the pid of a background process, then blocks on a foreground one
        let command = Execute::try_new("sh -c 'sleep 60 & echo $!; sleep 60'")
            .unwrap()
            .with_graceful_timeout(Duration::from_millis(500));
        let output = tokio::time::timeout(Duration::from_secs(5), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert_eq!(output.status.signal(), Some(15));
        let background_pid = String::from_utf8(output.stdout).unwrap();
        assert_killed(background_pid.trim()).await;
    }

    #[cfg(unix)]
    async fn is_running(pid: &str) -> bool {
        let output = tokio::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .await
            .expect("ps to be available");
        let stat = String::from_utf8_lossy(&output.stdout).trim().to_string();
        !stat.is_empty() && !stat.starts_with('Z')
    }

    #[cfg(unix)]
    async fn assert_killed(pid: &str) {
        for _ in 0..50 {
            if !is_running(pid).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("process {pid} is still running");
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn a_powershell_script_is_run_from_its_windows_path() {
        let ttd = tedge_test_utils::fs::TempTedgeDir::new();
        let script = ttd
            .file("greet.ps1")
            .with_raw_content("param($name) Write-Output \"hello $name\"")
            .path_buf();
        let mut actor = spawn_script_actor();

        let command = Execute::try_new(&format!("{script} world")).unwrap();
        let output = tokio::time::timeout(Duration::from_secs(30), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim(),
            "hello world"
        );
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn processes_started_by_the_script_are_killed_on_timeout() {
        let mut actor = spawn_script_actor();
        // A console process ignores the graceful close request, so it has to be forcefully killed
        let command = Execute::try_new("cmd /c ping -n 60 127.0.0.1")
            .unwrap()
            .with_graceful_timeout(Duration::from_millis(500))
            .with_forceful_timeout_extension(Duration::from_millis(500));
        let output = tokio::time::timeout(Duration::from_secs(10), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert!(!output.status.success());
        assert_eq!(
            tedge_utils::signals::killed_by_signal(&output.status),
            Some(9),
            "a script killed on timeout is reported as killed"
        );
    }

    #[tokio::test]
    #[cfg(windows)]
    async fn script_output_is_captured_on_windows() {
        let mut actor = spawn_script_actor();
        let command = Execute::try_new("cmd /c echo hello").unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), actor.await_response(command))
            .await
            .expect("execution timeout")
            .expect("result send error")
            .expect("execution error");

        assert!(output.status.success());
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "hello");
    }

    fn spawn_script_actor() -> ClientMessageBox<Execute, std::io::Result<Output>> {
        let mut actor = ScriptActor::builder();
        let handle = ClientMessageBox::new(&mut actor);
        tokio::spawn(actor.run());
        handle
    }
}
