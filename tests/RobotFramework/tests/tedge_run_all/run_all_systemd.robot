*** Settings ***
Documentation       The packaged tedge.service (`tedge run all`) under systemd: it runs the collectd
...                 mapper when run.all.collectd is set, its systemd watchdog is off by default,
...                 and once turned on with a drop-in it health-checks only its own components
...                 and lets systemd restart a process that is stuck or has lost its MQTT broker.

Resource            ../../resources/common.resource
Library             ThinEdgeIO

Suite Setup         Setup
Test Setup          Use The Packaged Tedge Service
Test Teardown       Restore The Separate Services

Test Tags           theme:supervisor    theme:monitoring


*** Variables ***
${WATCHDOG_DROPIN}      /etc/systemd/system/tedge.service.d/watchdog.conf


*** Test Cases ***
The tedge service runs the collectd mapper when run.all.collectd is set
    Execute Command    tedge config set run.all.collectd true
    Execute Command    systemctl restart tedge
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-mapper-collectd

    ${start}=    Get Unix Timestamp
    Execute Command    tedge mqtt pub collectd/localhost/temperature/value "$(date +%s.%N):25.5"
    Should Have MQTT Messages
    ...    topic=te/device/main///m/
    ...    message_contains="temperature":{"value":25.5}
    ...    date_from=${start}
    [Teardown]    Run Keywords
    ...    Execute Command    tedge config unset run.all.collectd
    ...    AND    Restore The Separate Services

The tedge service does not run the collectd mapper by default
    Execute Command    systemctl restart tedge
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-agent
    # The logs of the current process only
    ${output}=    Execute Command
    ...    journalctl --no-pager _SYSTEMD_INVOCATION_ID\=$(systemctl show tedge -p InvocationID --value)
    Should Contain    ${output}    started component=tedge-agent
    Should Not Contain    ${output}    component=tedge-mapper-collectd

The systemd watchdog of the tedge service is off by default
    ${watchdog}=    Execute Command    systemctl show tedge -p WatchdogUSec --value    strip=${True}
    Should Be Equal    ${watchdog}    0
    ${start}=    Get Unix Timestamp
    Sleep    20s    reason=Leave time for health checks, which must not be sent
    Should Not Have MQTT Messages    topic=te/+/+/+/+/cmd/health/check    date_from=${start}

The watchdog checks only the components of tedge run all, each on its own topic
    Turn On The Watchdog    12
    ${pid}=    Get Service PID    tedge
    ${start}=    Get Unix Timestamp
    Sleep    20s    reason=Leave time for several health checks and for the watchdog to fire
    Should Have MQTT Messages
    ...    topic=te/device/main/service/tedge-agent/cmd/health/check
    ...    minimum=2
    ...    date_from=${start}
    Should Not Have MQTT Messages    topic=te/device/main///cmd/health/check    date_from=${start}
    # Notified in time: not restarted
    ${pid_after}=    Get Service PID    tedge
    Should Be Equal    ${pid}    ${pid_after}

The watchdog restarts a stuck tedge run all
    Turn On The Watchdog    12
    ${pid}=    Get Service PID    tedge
    Execute Command    kill -STOP ${pid}
    Wait Until Keyword Succeeds    60s    2s    Service Should Have Been Restarted    ${pid}
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-agent

The watchdog restarts tedge run all while the MQTT broker does not answer
    Turn On The Watchdog    12
    ${pid}=    Get Service PID    tedge
    Execute Command    systemctl stop mosquitto
    Wait Until Keyword Succeeds    60s    2s    Service Should Have Been Restarted    ${pid}
    Execute Command    systemctl start mosquitto
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-agent
    # Healthy again: the restarted process stays up
    ${pid}=    Get Service PID    tedge
    Sleep    20s
    ${pid_after}=    Get Service PID    tedge
    Should Be Equal    ${pid}    ${pid_after}
    [Teardown]    Run Keywords
    ...    Execute Command    systemctl start mosquitto
    ...    AND    Restore The Separate Services


*** Keywords ***
Use The Packaged Tedge Service
    # The tedge service conflicts with the separate services: starting it stops them
    Execute Command    systemctl start tedge
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-agent

Turn On The Watchdog
    [Arguments]    ${seconds}
    Execute Command    mkdir -p /etc/systemd/system/tedge.service.d
    Execute Command    printf '[Service]\\nWatchdogSec\=${seconds}\\n' > ${WATCHDOG_DROPIN}
    Execute Command    systemctl daemon-reload && systemctl restart tedge
    ${watchdog}=    Execute Command    systemctl show tedge -p WatchdogUSec --value    strip=${True}
    Should Be Equal    ${watchdog}    ${seconds}s
    Wait Until Keyword Succeeds
    ...    60s    2s    Service Health Status Should Be Up    tedge-agent

Service Should Have Been Restarted
    [Arguments]    ${pid}
    # Restarted by systemd, by its watchdog: a new process is running
    ${new_pid}=    Get Service PID    tedge
    Should Not Be Equal As Integers    ${new_pid}    0
    Should Not Be Equal As Integers    ${new_pid}    ${pid}
    ${log}=    Execute Command    journalctl -u tedge --no-pager --since "-2min"
    Should Contain    ${log}    Watchdog timeout

Restore The Separate Services
    Get Logs
    Execute Command    rm -f ${WATCHDOG_DROPIN}
    Execute Command    systemctl daemon-reload
    Execute Command    systemctl stop tedge    ignore_exit_code=${True}
    Execute Command    systemctl reset-failed tedge    ignore_exit_code=${True}
    Execute Command    systemctl start tedge-agent tedge-mapper-c8y
