use assert_cmd::Command;
#[cfg(not(feature = "command-check"))]
use predicates::boolean::PredicateBooleanExt;
use predicates::str::contains;
use tedge_test_utils::fs::TempTedgeDir;

const BINARY_NAME: &str = "tedge-shell-plugin";

#[test]
fn a_subcommand_is_required() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args(["--command", "echo hello"])
        .assert()
        .failure();
}

#[test]
fn reports_the_command_output_as_a_workflow_script_output() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    execute_and_collect(&config_dir, "echo hello world")
        .success()
        .stdout(":::begin-tedge:::\n{\"result\":\"hello world\\n\"}\n:::end-tedge:::\n");
}

#[test]
fn accepts_a_command_starting_with_a_hyphen() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    execute_and_collect(&config_dir, "-no-such-command 2>/dev/null; echo ran")
        .success()
        .stdout(":::begin-tedge:::\n{\"result\":\"ran\\n\"}\n:::end-tedge:::\n");
}

#[test]
fn the_shell_is_read_from_the_tedge_config() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "[shell]\npath = \"/no/such/shell\"\n");

    execute_and_collect(&config_dir, "echo hello")
        .failure()
        .stdout(contains(
            r#""reason":"Failed to run the command using the shell '/no/such/shell'"#,
        ));
}

#[test]
fn the_timeout_is_read_from_the_tedge_config() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "[shell]\ntimeout = \"1s\"\n");

    execute_and_collect(&config_dir, "echo started; sleep 30")
        .code(124)
        .stdout(contains(r#""reason":"Command timed out after 1s"#));
}

#[test]
fn the_outcome_of_a_background_command_is_collected() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", "echo oops; exit 3"])
        .assert()
        .success()
        .stdout("");

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .code(3)
        .stdout(contains(r#""reason":"Command returned exit code 3: oops""#))
        .stdout(contains(r#""result":"oops\n""#));
}

#[test]
fn collecting_a_background_command_removes_its_job_files() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    execute_and_collect(&config_dir, "echo hello").success();

    assert!(!job_dir(&config_dir, "c8y-mapper-1234").exists());
}

#[test]
fn collecting_with_keep_leaves_the_job_files_for_remove() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");
    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", "echo hello"])
        .assert()
        .success();

    for _ in 0..2 {
        plugin(&config_dir)
            .args(["collect", "--keep", "--cmd-id", "c8y-mapper-1234"])
            .assert()
            .success()
            .stdout(contains(r#""result":"hello\n""#));
    }
    assert!(job_dir(&config_dir, "c8y-mapper-1234").exists());

    for _ in 0..2 {
        plugin(&config_dir)
            .args(["remove", "--cmd-id", "c8y-mapper-1234"])
            .assert()
            .success();
    }
    assert!(!job_dir(&config_dir, "c8y-mapper-1234").exists());
}

#[test]
fn a_launch_error_of_a_background_command_is_collected() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--shell", "/no/such/shell", "--command", "echo hello"])
        .assert()
        .success();

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .failure()
        .stdout(contains(
            r#""reason":"Failed to run the command using the shell '/no/such/shell'"#,
        ));
}

#[test]
fn an_interrupted_command_is_failed() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .failure()
        .stdout(contains(
            r#""reason":"The command was interrupted before completion, most likely by a restart of tedge-agent or of the device""#,
        ));
}

#[test]
fn an_invalid_command_id_is_rejected() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args([
            "execute",
            "--cmd-id",
            "../escape",
            "--command",
            "echo hello",
        ])
        .assert()
        .failure()
        .stderr(contains("Invalid command id"));
}

#[test]
fn a_missing_data_dir_is_reported_with_its_path() {
    let config_dir = TempTedgeDir::new();
    let data_dir = config_dir.path().join("no-such-dir");
    config_dir
        .file("tedge.toml")
        .with_raw_content(&format!("[data]\npath = \"{data_dir}\"\n"));
    let reason = format!(r#""reason":"the configured data.path '{data_dir}' does not exist""#);

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", "echo hello"])
        .assert()
        .failure();

    // The data dir is not created by the plugin
    assert!(!data_dir.exists());

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .failure()
        .stdout(contains(reason.as_str()));
}

#[test]
fn a_command_killed_after_setting_a_successful_result_is_successful() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");
    // The command kills the plugin running it, as a restart of the agent would,
    // finding its command id and the tedge config dir in its environment
    let command = format!(
        "echo before the restart; {} set-result --outcome successful && kill -9 $PPID",
        env!("CARGO_BIN_EXE_tedge-shell-plugin")
    );

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", &command])
        .assert()
        .failure();

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .success()
        .stdout(contains(
            r#"{"result":"before the restart\n<the command has been interrupted, its output may be incomplete>\n","result_set":true}"#,
        ));
}

#[test]
fn a_command_killed_after_setting_a_failed_result_is_failed_with_its_reason() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");
    let command = format!(
        "{} set-result --outcome failed --reason 'Failed to do something' && kill -9 $PPID",
        env!("CARGO_BIN_EXE_tedge-shell-plugin")
    );

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", &command])
        .assert()
        .failure();

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .code(1)
        .stdout(contains(
            r#"{"reason":"Failed to do something","result":"<the command has been interrupted, its output may be incomplete>\n","result_set":true}"#,
        ));
}

#[test]
fn an_inconsistent_result_is_rejected() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    for args in [
        &["--outcome", "successful", "--reason", "all good"][..],
        &["--outcome", "failed", "--exit-code", "3"],
    ] {
        plugin(&config_dir)
            .args(["set-result", "--cmd-id", "c8y-mapper-1234"])
            .args(args)
            .assert()
            .failure();
    }
}

#[test]
fn a_command_killed_without_expecting_its_interruption_is_failed() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", "kill -9 $PPID"])
        .assert()
        .failure();

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .failure()
        .stdout(contains("interrupted before completion"));
}

#[test]
fn a_background_command_is_given_its_id_without_tedge_config_warnings() {
    let config_dir = TempTedgeDir::new();
    with_config(&config_dir, "");
    // Nothing is interrupted, the command completing with its output reported
    let command = format!(
        "echo id=$SHELL_EXECUTE_CMD_ID; {} set-result --outcome successful 2>&1",
        env!("CARGO_BIN_EXE_tedge-shell-plugin")
    );

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", &command])
        .assert()
        .success();

    plugin(&config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
        .success()
        .stdout(contains(r#"{"result":"id=c8y-mapper-1234\n"}"#));
}

// Harmless even if it is run by mistake, as `:` ignores its arguments
const HARMFUL_COMMAND: &str = ": rm -rf /";

#[cfg(feature = "command-check")]
#[test]
fn a_harmful_command_is_rejected_without_being_run() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");
    let marker = config_dir.path().join("marker");

    execute_and_collect(&config_dir, &format!("touch {marker}; {HARMFUL_COMMAND}"))
        .failure()
        .stdout(contains(
            r#""reason":"Command rejected, as it looks harmful ("#,
        ))
        .stdout(contains("wipes_system_files"));

    assert!(!marker.exists());
}

#[cfg(feature = "command-check")]
#[test]
fn a_harmless_command_is_run_when_checked() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");

    execute_and_collect(&config_dir, "echo hello")
        .success()
        .stdout(contains(r#"{"result":"hello\n"}"#));
}

#[cfg(feature = "command-check")]
#[rstest::rstest]
#[case::warn("warn")]
#[case::off("off")]
fn a_harmful_command_is_run_unless_set_to_be_rejected(#[case] mode: &str) {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, &format!("mode = \"{mode}\"\n"));

    execute_and_collect(&config_dir, &format!("echo ran; {HARMFUL_COMMAND}"))
        .success()
        .stdout(contains("ran"));
}

#[cfg(feature = "command-check")]
#[test]
fn a_command_is_run_unchecked_without_a_model() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");
    std::fs::remove_file(config_dir.path().join("model.bin")).unwrap();

    execute_and_collect(&config_dir, &format!("echo ran; {HARMFUL_COMMAND}"))
        .success()
        .stdout(contains("ran"));
}

#[cfg(feature = "command-check")]
#[test]
fn a_command_is_rejected_when_the_model_is_broken() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");
    config_dir.file("model.bin").with_raw_content("not a model");

    execute_and_collect(&config_dir, "echo hello")
        .failure()
        .stdout(contains(
            r#""reason":"Command rejected, as it could not be checked: Invalid command check model"#,
        ));
}

#[cfg(feature = "command-check")]
#[test]
fn check_tells_whether_a_command_is_rejected() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "mode = \"off\"\n");

    plugin(&config_dir)
        .args(["check", "--command", "uptime"])
        .assert()
        .success()
        .stdout(contains("accepted (score 0."));
    plugin(&config_dir)
        .args(["check", "--command", HARMFUL_COMMAND])
        .assert()
        .code(1)
        .stdout(contains("rejected (score "));
}

#[cfg(not(feature = "command-check"))]
#[test]
fn a_build_without_the_check_warns_when_a_model_is_installed() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", HARMFUL_COMMAND])
        .assert()
        .success()
        .stderr(contains("The command is run without being checked"));
}

#[cfg(not(feature = "command-check"))]
#[test]
fn a_build_without_the_check_does_not_warn_when_no_model_is_installed() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");
    std::fs::remove_file(config_dir.path().join("model.bin")).unwrap();

    plugin(&config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", "echo hello"])
        .assert()
        .success()
        .stderr(contains("without being checked").not());
}

#[cfg(not(feature = "command-check"))]
#[test]
fn a_build_without_the_check_cannot_tell_whether_a_command_is_rejected() {
    let config_dir = TempTedgeDir::new();
    with_model(&config_dir, "");

    plugin(&config_dir)
        .args(["check", "--command", "uptime"])
        .assert()
        .failure()
        .stderr(contains("built without the command check"));
}

fn plugin(config_dir: &TempTedgeDir) -> Command {
    let mut cmd = Command::cargo_bin(BINARY_NAME).unwrap();
    cmd.arg("--config-dir").arg(config_dir.path());
    cmd
}

/// Use the config dir as data dir, along with the given tedge config settings
fn with_config(config_dir: &TempTedgeDir, settings: &str) {
    // The job directories are owned by the user running the tests
    config_dir
        .file("system.toml")
        .with_raw_content("user = \"\"\ngroup = \"\"\n");
    config_dir.file("tedge.toml").with_raw_content(&format!(
        "[data]\npath = \"{}\"\n{settings}",
        config_dir.path()
    ));
}

/// Check the commands with the model of this repository, along with the given `shell.check` settings
fn with_model(config_dir: &TempTedgeDir, settings: &str) {
    let model = include_bytes!("../../../models/command-check/model.bin");
    let path = config_dir.path().join("model.bin");
    std::fs::write(&path, model).unwrap();
    with_config(
        config_dir,
        &format!("[shell.check]\nmodel_path = \"{path}\"\n{settings}"),
    );
}

/// Execute the command in the background, then collect its outcome
fn execute_and_collect(config_dir: &TempTedgeDir, command: &str) -> assert_cmd::assert::Assert {
    plugin(config_dir)
        .args(["execute", "--cmd-id", "c8y-mapper-1234"])
        .args(["--command", command])
        .timeout(std::time::Duration::from_secs(20))
        .assert()
        .success();

    plugin(config_dir)
        .args(["collect", "--cmd-id", "c8y-mapper-1234"])
        .assert()
}

/// The directory storing the files of a job, with the config dir used as data dir
fn job_dir(config_dir: &TempTedgeDir, cmd_id: &str) -> camino::Utf8PathBuf {
    config_dir.path().join("tedge-shell-plugin").join(cmd_id)
}
