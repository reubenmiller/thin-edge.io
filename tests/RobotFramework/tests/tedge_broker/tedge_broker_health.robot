*** Settings ***
Documentation       tedge-broker reports its health as the other thin-edge.io services do, and the
...                 tedge diag plugin 09_tedge_broker collects what helps to debug it.
...
...                 tedge-broker registers itself as the service tedge-broker of the device, keeps
...                 its health status retained on te/device/main/service/tedge-broker/status/health,
...                 answers health checks, and publishes down when it is stopped.
...
...                 The suite switches the device from mosquitto to the tedge-broker service, as
...                 .github/system-tests/tedge-broker/bootstrap-tedge-broker-dropin.sh does, unless
...                 the device already uses it.

Resource            ../../resources/common.resource
Library             String
Library             Cumulocity
Library             ThinEdgeIO

Suite Setup         Custom Setup
Suite Teardown      Get Suite Logs

Test Tags           theme:monitoring    theme:troubleshooting    theme:mqtt    theme:tedge-broker


*** Variables ***
${HEALTH_TOPIC}     te/device/main/service/tedge-broker/status/health
${DIAG_PLUGINS}     /setup/tedge-broker-diag-plugins


*** Test Cases ***
tedge-broker registers itself as a service
    ${registration}=    Execute Command
    ...    tedge mqtt sub te/device/main/service/tedge-broker --retained-only --duration 2s --no-topic
    ...    strip=${True}
    ${registration}=    Evaluate    json.loads($registration)    modules=json
    Should Be Equal    ${registration["@type"]}    service
    Should Be Equal    ${registration["@parent"]}    device/main//
    Should Be Equal    ${registration["name"]}    tedge-broker

tedge-broker keeps its health status up while it runs
    ${pid}=    Service Should Be Running    tedge-broker
    ${health}=    Service Health Status Should Be Up    tedge-broker
    Should Be Equal As Integers    ${health["pid"]}    ${pid}
    Should Be True    "time" in $health

tedge-broker answers health checks
    ${pid}=    Service Should Be Running    tedge-broker
    # The retained status, then the answer to the check
    ${output}=    Execute Command
    ...    sh -c '(sleep 1; tedge mqtt pub te/device/main/service/tedge-broker/cmd/health/check "") & tedge mqtt sub ${HEALTH_TOPIC} --count 2 --duration 10s --no-topic'
    ${answers}=    Get Lines Containing String    ${output}    "status":"up"
    ${count}=    Get Line Count    ${answers}
    Should Be Equal As Integers    ${count}    2
    Should Contain    ${answers}    "pid":${pid}

tedge-broker answers health checks sent to all the services of the device
    ${output}=    Execute Command
    ...    sh -c '(sleep 1; tedge mqtt pub "te/device/main///cmd/health/check" "") & tedge mqtt sub ${HEALTH_TOPIC} --count 2 --duration 10s --no-topic'
    ${answers}=    Get Lines Containing String    ${output}    "status":"up"
    ${count}=    Get Line Count    ${answers}
    Should Be Equal As Integers    ${count}    2

tedge-broker is shown as a service of the device in Cumulocity
    External Identity Should Exist    ${DEVICE_SN}:device:main:service:tedge-broker    show_info=False
    Cumulocity.Managed Object Should Have Fragment Values    status\=up    timeout=90

The diag plugin collects the state of a running tedge-broker
    # A secret in a setting, which the plugin must not collect
    Execute Command    tedge config set broker.leaf.url nats://leafuser:leafsecret@hub.example.com:7422
    Collect Diagnostics    running

    Diag File Should Contain    running    tedge-broker-active.txt    Active broker: tedge-broker
    Diag File Should Contain    running    tedge-broker-journal.log    tedge-broker
    Diag File Should Contain    running    tedge-broker-config.txt    broker.state.path=
    Diag File Should Contain    running    tedge-broker-config.txt    broker.leaf.url=nats://<redacted>@hub.example.com:7422
    Diag File Should Contain    running    tedge-broker-state.txt    Sizes (KiB)
    Diag File Should Contain    running    tedge-broker-health.log    "status":"up"
    Diag File Should Contain    running    tedge-nats-stream-ls.log    TEDGE
    Execute Command    grep -r leafsecret /results/running/09_tedge_broker    exp_exit_code=1
    [Teardown]    Execute Command    tedge config unset broker.leaf.url

tedge-broker publishes down when it is stopped
    ${pid}=    Service Should Be Running    tedge-broker
    # A client subscribed while the broker stops receives down before it is disconnected
    Execute Command
    ...    sh -c 'nohup tedge mqtt sub ${HEALTH_TOPIC} --no-topic --duration 15s > /tmp/tedge-broker-health.log 2>&1 &'
    Sleep    2s    reason=Let the client subscribe
    Stop Service    tedge-broker
    Service Should Be Stopped    tedge-broker
    ${output}=    Execute Command    cat /tmp/tedge-broker-health.log
    Should Contain    ${output}    "status":"down"
    Should Contain    ${output}    "pid":${pid}
    [Teardown]    Start Service    tedge-broker

The diag plugin succeeds when tedge-broker is not running
    Stop Service    tedge-broker
    Collect Diagnostics    stopped
    Diag File Should Contain    stopped    tedge-broker-active.txt    Active broker: none is running
    Diag File Should Contain    stopped    tedge-broker-state.txt    Sizes (KiB)
    Execute Command    test -e /results/stopped/09_tedge_broker/tedge-broker-health.log    exp_exit_code=1
    [Teardown]    Start Service    tedge-broker

tedge-broker comes back up after a restart
    Restart Service    tedge-broker
    ${pid}=    Service Should Be Running    tedge-broker
    ${health}=    Wait Until Keyword Succeeds    30s    2s    Service Health Status Should Be Up    tedge-broker
    Should Be Equal As Integers    ${health["pid"]}    ${pid}


*** Keywords ***
Custom Setup
    ${DEVICE_SN}=    Setup    connect=${False}
    Set Suite Variable    ${DEVICE_SN}
    Use tedge-broker
    Execute Command    tedge connect c8y
    Service Should Be Running    tedge-broker
    Wait Until Keyword Succeeds    30s    2s    Service Health Status Should Be Up    tedge-broker
    # Only the plugin of this suite, so that the other plugins do not decide the outcome
    Execute Command
    ...    mkdir -p ${DIAG_PLUGINS} && cp /usr/share/tedge/diag-plugins/09_tedge_broker.sh ${DIAG_PLUGINS}/
    Execute Command    mkdir -p /results

Use tedge-broker
    [Documentation]    Replace mosquitto with the tedge-broker service, on the same port,
    ...    as bootstrap-tedge-broker-dropin.sh does, unless tedge-broker already runs
    ${active}=    Execute Command    systemctl is-active tedge-broker    ignore_exit_code=${True}    strip=${True}
    IF    "${active}" == "active"    RETURN
    # tedge-broker serves only the plain listener: point the local clients at it
    Execute Command
    ...    for key in mqtt.client.port mqtt.client.auth.ca_file mqtt.client.auth.cert_file mqtt.client.auth.key_file; do tedge config unset "$key"; done
    # tedge-broker has no mosquitto bridge
    Execute Command    tedge config set mqtt.bridge.built_in true
    Execute Command    systemctl disable --now mosquitto
    Execute Command    systemctl enable --now tedge-broker
    Wait Until Keyword Succeeds
    ...    30s
    ...    1s
    ...    Execute Command
    ...    nc -z 127.0.0.1 "$(tedge config get mqtt.bind.port)"
    # Retained messages were mosquitto's: let the running components publish theirs again
    Execute Command    systemctl try-restart tedge-agent

Collect Diagnostics
    [Arguments]    ${name}
    Execute Command
    ...    tedge diag collect --plugin-dir ${DIAG_PLUGINS} --keep-dir --output-dir /results --name ${name}
    Execute Command    test -s /results/${name}/09_tedge_broker/output.log

Diag File Should Contain
    [Arguments]    ${name}    ${filename}    ${expected}
    ${content}=    Execute Command    cat /results/${name}/09_tedge_broker/${filename}
    Should Contain    ${content}    ${expected}
