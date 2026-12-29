use super::*;
use crate::operation_checks::OperationChecksConfig;
use rstest::rstest;

const ACCEPT: &str = "exit 0";
const REFUSE: &str = "echo 'not signed' >&2; exit 1";
/// Answers once the file created by [`let_blocked_check_answer`] exists
const BLOCK: &str = r#"while [ ! -e "$0.go" ]; do sleep 0.05; done"#;

const NOTIFICATIONS: &str = "c8y/devicecontrol/notifications";

type TestMqtt = TestMqttBox<TimedMessageBox<MockMqttBoxUnbuffered>>;

#[tokio::test]
async fn accepted_operation_is_started() {
    let (_mapper, mut mqtt) =
        spawn_mapper_with_checks(&[("first", ACCEPT), ("second", ACCEPT)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    assert_restarted(&mut mqtt, "1").await;
}

#[tokio::test]
async fn refused_operation_is_failed_and_reported_on_its_target() {
    let (_mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", REFUSE)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Restart", "not signed").await;
    assert_received_includes_json(
        &mut mqtt,
        [
            (
                "te/device/main///e/operation_refused",
                json!({"text": "Refused c8y_Restart operation: not signed"}),
            ),
            (
                "te/device/main///a/operation_refused_c8y_Restart",
                json!({
                    "text": "Refused c8y_Restart operation: not signed\nAll the refusals are in the events of type operation_refused",
                    "severity": "major"
                }),
            ),
        ],
    )
    .await;
    assert!(mqtt.none(|m| m.topic.name.contains("/cmd/restart/")));
}

#[tokio::test]
async fn a_long_reason_is_given_in_full_by_the_event_only() {
    let script = "printf 'é%.0s' $(seq 5000) >&2; exit 1";
    let (_mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", script)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    let reason = "é".repeat(5000);
    assert_received_contains_str(
        &mut mqtt,
        [("te/device/main///e/operation_refused", reason.as_str())],
    )
    .await;
    assert_received_contains_str(
        &mut mqtt,
        [(
            "te/device/main///a/operation_refused_c8y_Restart",
            "é\\nAll the refusals",
        )],
    )
    .await;
    assert!(mqtt.none(|m| m.topic.name.contains("///a/") && m.payload_bytes().len() > 1200));
}

#[tokio::test]
async fn refused_operation_of_a_child_device_is_reported_on_the_child_device() {
    let (_mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", REFUSE)]).await;
    register_child(&mut mqtt).await;

    let operation = restart("1", "test-device:device:child1");
    publish(&mut mqtt, NOTIFICATIONS, operation).await;

    let topic = "c8y/s/us/test-device:device:child1";
    assert_refused(&mut mqtt, topic, "c8y_Restart", "not signed").await;
    assert_received_contains_str(
        &mut mqtt,
        [
            ("te/device/child1///e/operation_refused", "not signed"),
            (
                "te/device/child1///a/operation_refused_c8y_Restart",
                "not signed",
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn refused_operation_of_an_unknown_device_is_reported_on_the_main_device() {
    let (_mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", REFUSE)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "unknown")).await;

    assert_received_contains_str(
        &mut mqtt,
        [("te/device/main///e/operation_refused", "not signed")],
    )
    .await;
}

#[rstest]
#[case::exits_without_a_reason(
    "check",
    "exit 3",
    "Refused by operation check 'check' (exit status: 3)"
)]
#[case::killed_by_a_signal("check", "kill -9 $$", "Refused by operation check 'check' (signal: 9")]
#[case::gives_details_before_the_reason(
    "check",
    "echo details >&2; echo the reason >&2; echo >&2; exit 1",
    "the reason"
)]
#[case::is_missing("other", ACCEPT, "Operation check 'check' failed: cannot run")]
#[case::is_a_path("../checks/check", ACCEPT, "Invalid operation check '../checks/check'")]
#[tokio::test]
async fn operation_is_refused_when_a_check(
    #[case] installed: &str,
    #[case] script: &str,
    #[case] reason: &str,
) {
    let dir = TempTedgeDir::new();
    let mut checks = install_checks(&dir, &[(installed, script)]);
    if installed == "other" {
        checks.checks = vec!["check".to_owned()];
    }
    let (_mapper, mut mqtt) = spawn_mapper_using(dir, checks).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Restart", reason).await;
}

#[tokio::test]
async fn operation_is_refused_when_a_check_does_not_answer_in_time() {
    let dir = TempTedgeDir::new();
    let checks = OperationChecksConfig {
        timeout: Duration::from_millis(200),
        // The output of the check is kept open by the process it starts
        ..install_checks(&dir, &[("check", "sleep 60 & wait")])
    };
    let (_mapper, mut mqtt) = spawn_mapper_using(dir, checks).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    let reason = "Operation check 'check' failed: no answer within 200ms";
    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Restart", reason).await;
}

#[tokio::test]
async fn checks_following_a_refusal_are_not_run() {
    let (mapper, mut mqtt) =
        spawn_mapper_with_checks(&[("first", REFUSE), ("second", r#"touch "$0.ran""#)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;

    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Restart", "not signed").await;
    assert!(!mapper.path().join("checks/second.ran").exists());
}

#[tokio::test]
async fn operations_are_started_in_the_order_they_are_received() {
    let block_first = format!(r#"grep -q '"id":"1"' || exit 0; {BLOCK}"#);
    let (mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", &block_first)]).await;

    let first = restart("1", "test-device");
    let second = restart("2", "test-device");
    publish(&mut mqtt, NOTIFICATIONS, format!("{first}\n{second}")).await;
    let_blocked_check_answer(&mapper);

    let mut started = vec![];
    while started.len() < 2 {
        let message = mqtt.recv().await.expect("both operations are started");
        started.extend(
            message
                .topic
                .name
                .strip_prefix("te/device/main///cmd/restart/c8y-mapper-")
                .map(<_>::to_owned),
        );
    }
    assert_eq!(started, ["1", "2"]);
}

#[tokio::test]
async fn other_messages_are_processed_while_an_operation_is_checked() {
    let (mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", BLOCK)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;
    register_child(&mut mqtt).await;
    assert!(mqtt.none(|m| m.topic.name.contains("/cmd/restart/")));

    let_blocked_check_answer(&mapper);
    assert_restarted(&mut mqtt, "1").await;
}

#[tokio::test]
async fn operation_received_twice_is_checked_once() {
    let (mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", r#"echo >> "$0.runs""#)]).await;

    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;
    publish(&mut mqtt, NOTIFICATIONS, restart("1", "test-device")).await;
    // The checks being run one at a time, the duplicate is known to be ignored once this one is started
    publish(&mut mqtt, NOTIFICATIONS, restart("2", "test-device")).await;
    assert_restarted(&mut mqtt, "2").await;

    let runs = std::fs::read_to_string(mapper.path().join("checks/check.runs")).unwrap();
    assert_eq!(runs.lines().count(), 2);
}

#[tokio::test]
async fn check_reads_the_operation_on_its_standard_input() {
    let (mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", r#"cat > "$0.input""#)]).await;
    register_child(&mut mqtt).await;

    let operation = restart("1", "test-device:device:child1");
    publish(&mut mqtt, NOTIFICATIONS, operation.clone()).await;
    assert_received_contains_str(
        &mut mqtt,
        [("te/device/child1///cmd/restart/c8y-mapper-1", "init")],
    )
    .await;

    assert_eq!(
        check_input(&mapper),
        json!({
            "version": 1,
            "device": "test-device:device:child1",
            "name": "c8y_Restart",
            "operation": serde_json::from_str::<serde_json::Value>(&operation).unwrap(),
        })
    );
}

#[tokio::test]
async fn check_reads_a_smartrest_operation_on_its_standard_input() {
    let (mapper, mut mqtt) = spawn_with_smartrest_operation(r#"cat > "$0.input""#).await;

    publish(&mut mqtt, "c8y/s/ds", "511,test-device,uptime").await;
    assert_received_contains_str(&mut mqtt, [("c8y/s/us", "503,c8y_Command")]).await;

    assert_eq!(
        check_input(&mapper),
        json!({
            "version": 1,
            "device": "test-device",
            "name": "c8y_Command",
            "smartrest": "511,test-device,uptime",
        })
    );
}

#[tokio::test]
async fn refused_smartrest_operation_is_not_run() {
    let (mapper, mut mqtt) = spawn_with_smartrest_operation(REFUSE).await;

    publish(&mut mqtt, "c8y/s/ds", "511,test-device,uptime").await;

    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Command", "not signed").await;
    assert!(!mapper.path().join("command.ran").exists());
}

#[tokio::test]
async fn smartrest_operation_received_again_while_checked_is_run_once() {
    let (mapper, mut mqtt) = spawn_with_smartrest_operation(BLOCK).await;

    publish(&mut mqtt, "c8y/s/ds", "511,test-device,first").await;
    publish(&mut mqtt, "c8y/s/ds", "511,test-device,first").await;
    // The checks being run one at a time, the duplicate is known to be ignored once this one is run
    publish(&mut mqtt, "c8y/s/ds", "511,test-device,second").await;
    let_blocked_check_answer(&mapper);

    // The commands are run concurrently, so they can end in any order
    for _ in 0..2 {
        assert_received_contains_str(&mut mqtt, [("c8y/s/us", "503,c8y_Command")]).await;
    }
    let ran = std::fs::read_to_string(mapper.path().join("command.ran")).unwrap();
    let mut ran: Vec<&str> = ran.lines().collect();
    ran.sort_unstable();
    assert_eq!(ran, ["511,test-device,first", "511,test-device,second"]);
}

#[tokio::test]
async fn smartrest_operation_can_be_sent_again_once_checked() {
    let (_mapper, mut mqtt) = spawn_with_smartrest_operation(REFUSE).await;

    for _ in 0..2 {
        publish(&mut mqtt, "c8y/s/ds", "511,test-device,uptime").await;
        assert_refused(&mut mqtt, "c8y/s/us", "c8y_Command", "not signed").await;
    }
}

#[tokio::test]
async fn operation_is_refused_when_its_handler_changes_while_it_is_checked() {
    let dir = TempTedgeDir::new();
    let ran = dir.path().join("command.ran");
    let operations = dir.dir("operations").dir("c8y");
    operations
        .file("c8y_B")
        .with_raw_content("[exec]\non_fragment = \"c8y_B\"\ncommand = \"true\"\n");
    let config = C8yMapperConfig {
        operation_checks: install_checks(&dir, &[("check", BLOCK)]),
        ..test_mapper_config(&dir)
    };
    let handle = spawn_c8y_mapper_actor_with_config(&dir, config, true).await;
    let mut fs = handle.fs;
    let mut mqtt = handle.mqtt.with_timeout(TEST_TIMEOUT_MS);

    let operation = json!({
        "id": "1",
        "status": "PENDING",
        "c8y_A": {},
        "c8y_B": {},
        "externalSource": {"externalId": "test-device", "type": "c8y_Serial"}
    });
    publish(&mut mqtt, NOTIFICATIONS, operation.to_string()).await;
    // Processed after the operation, which is thus being checked as c8y_B
    register_child(&mut mqtt).await;
    let file = operations.file("c8y_A").with_raw_content(&format!(
        "[exec]\non_fragment = \"c8y_A\"\ncommand = \"touch {ran}\"\n"
    ));
    fs.send(FsWatchEvent::FileCreated(file.std_path().to_path_buf()))
        .await
        .unwrap();
    assert_received_contains_str(&mut mqtt, [("c8y/s/us", "114,c8y_A,c8y_B")]).await;
    dir.dir("checks").file("check.go");

    let reason = "The operation files have changed while the operation was checked";
    assert_refused(&mut mqtt, "c8y/s/us", "c8y_B", reason).await;
    assert!(!ran.exists());
}

#[rstest]
#[case::on_the_default_topic(NOTIFICATIONS)]
#[case::on_the_topic_of_its_operation_file("c8y/custom/operation/one")]
#[tokio::test]
async fn refused_custom_json_operation_is_not_run(#[case] topic: &str) {
    let dir = TempTedgeDir::new();
    let ran = dir.path().join("command.ran");
    dir.dir("operations")
        .dir("c8y")
        .file("c8y_Command")
        .with_raw_content(&format!(
        "[exec]\ntopic = \"{topic}\"\non_fragment = \"c8y_Command\"\ncommand = \"touch {ran}\"\n"
    ));
    let checks = install_checks(&dir, &[("check", REFUSE)]);
    let (_mapper, mut mqtt) = spawn_mapper_using(dir, checks).await;

    let command = operation("1", "test-device", "c8y_Command", json!({"text": "uptime"}));
    publish(&mut mqtt, topic, command).await;

    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Command", "not signed").await;
    assert!(!ran.exists());
}

#[rstest]
#[case::has_no_handler("c8y_Unknown")]
#[case::is_disabled("c8y_SoftwareUpdate")]
#[tokio::test]
async fn operation_is_not_refused_when_it(#[case] ignored: &str) {
    let dir = TempTedgeDir::new();
    let mut config = test_mapper_config(&dir);
    config.capabilities.software_update = false;
    config.operation_checks = install_checks(&dir, &[("check", REFUSE)]);
    let (_mapper, mut mqtt) = spawn_mapper_with_config(dir, config).await;

    publish(
        &mut mqtt,
        NOTIFICATIONS,
        operation("1", "test-device", ignored, json!([])),
    )
    .await;
    // The checks being run one at a time, the first operation is known to be ignored once this one is refused
    publish(&mut mqtt, NOTIFICATIONS, restart("2", "test-device")).await;
    assert_refused(&mut mqtt, "c8y/s/us", "c8y_Restart", "not signed").await;

    assert!(mqtt.none(|m| m.payload_str().unwrap().contains(ignored) && m.topic.name == "c8y/s/us"));
}

#[tokio::test]
async fn check_can_accept_a_large_operation_without_reading_it() {
    let (_mapper, mut mqtt) = spawn_mapper_with_checks(&[("check", ACCEPT)]).await;

    // Larger than the buffer of a pipe
    let restart = json!({"padding": "x".repeat(1024 * 1024)});
    let operation = operation("1", "test-device", "c8y_Restart", restart);
    publish(&mut mqtt, NOTIFICATIONS, operation).await;

    assert_restarted(&mut mqtt, "1").await;
}

fn operation(id: &str, device: &str, name: &str, fragment: serde_json::Value) -> String {
    json!({
        "id": id,
        "status": "PENDING",
        name: fragment,
        "externalSource": {"externalId": device, "type": "c8y_Serial"}
    })
    .to_string()
}

fn restart(id: &str, device: &str) -> String {
    operation(id, device, "c8y_Restart", json!({}))
}

/// Installs shell scripts as the checks to run, in this order
fn install_checks(dir: &TempTedgeDir, checks: &[(&str, &str)]) -> OperationChecksConfig {
    let checks_dir = dir.dir("checks").path_buf();
    for (name, script) in checks {
        with_exec_permission(checks_dir.join(name), &format!("#!/bin/sh\n{script}\n"));
    }
    OperationChecksConfig {
        dir: checks_dir,
        checks: checks.iter().map(|(name, _)| name.to_string()).collect(),
        ..OperationChecksConfig::default()
    }
}

async fn spawn_mapper_with_checks(checks: &[(&str, &str)]) -> (TestMapper, TestMqtt) {
    let dir = TempTedgeDir::new();
    let checks = install_checks(&dir, checks);
    spawn_mapper_using(dir, checks).await
}

async fn spawn_mapper_using(
    dir: TempTedgeDir,
    operation_checks: OperationChecksConfig,
) -> (TestMapper, TestMqtt) {
    let config = C8yMapperConfig {
        operation_checks,
        ..test_mapper_config(&dir)
    };
    spawn_mapper_with_config(dir, config).await
}

/// Spawns a mapper with one check and with a SmartREST operation adding its line to the file `command.ran`
async fn spawn_with_smartrest_operation(check: &str) -> (TestMapper, TestMqtt) {
    let dir = TempTedgeDir::new();
    let command = dir.path().join("command");
    with_exec_permission(&command, "#!/bin/sh\necho \"$1\" >> \"$0.ran\"\n");
    dir.dir("operations")
        .dir("c8y")
        .file("c8y_Command")
        .with_raw_content(&format!(
            "[exec]\ntopic = \"c8y/s/ds\"\non_message = \"511\"\ncommand = \"{command}\"\n"
        ));
    let checks = install_checks(&dir, &[("check", check)]);
    spawn_mapper_using(dir, checks).await
}

fn let_blocked_check_answer(mapper: &TestMapper) {
    mapper.dir("checks").file("check.go");
}

fn check_input(mapper: &TestMapper) -> serde_json::Value {
    let input = std::fs::read(mapper.path().join("checks/check.input")).unwrap();
    serde_json::from_slice(&input).unwrap()
}

async fn register_child(mqtt: &mut TestMqtt) {
    let registration = json!({"@type": "child-device", "@id": "test-device:device:child1"});
    publish(mqtt, "te/device/child1//", registration.to_string()).await;
    assert_received_contains_str(mqtt, [("c8y/s/us", "101,test-device:device:child1")]).await;
}

async fn assert_restarted(mqtt: &mut TestMqtt, id: &str) {
    let topic = format!("te/device/main///cmd/restart/c8y-mapper-{id}");
    assert_received_contains_str(mqtt, [(topic.as_str(), "init")]).await;
}

async fn assert_refused(mqtt: &mut TestMqtt, topic: &str, name: &str, reason: &str) {
    let executing = format!("501,{name}");
    let failed = format!("502,{name},{reason}");
    assert_received_contains_str(mqtt, [(topic, executing.as_str())]).await;
    assert_received_contains_str(mqtt, [(topic, failed.as_str())]).await;
}
