*** Settings ***
Documentation       The packaged tedge-broker service loses no acknowledged message when it is killed.
...
...                 What is not synced to the disk yet is in /run/tedge-broker, in RAM. The service starts
...                 as root, so systemd gives that directory back to root on each start, and the broker
...                 has to give it, with all that is in it, to its own user again.

Resource            ../../resources/common.resource
Library             ThinEdgeIO

Suite Setup         Custom Setup
Suite Teardown      Get Suite Logs

Test Tags           theme:mqtt    theme:tedge-broker


*** Variables ***
${SESSION}      mosquitto_sub --id crash-queue --disable-clean-session --qos 1 --topic test/crash/queue


*** Test Cases ***
Retained and queued messages survive a crash of the broker
    # A client with a persistent session, offline from now on (27: timed out)
    Execute Command    ${SESSION} -W 2    exp_exit_code=27
    FOR    ${n}    IN RANGE    1    4
        Execute Command    tedge mqtt pub --retain --qos 1 test/crash/retained/${n} "retained ${n}"
        Execute Command    tedge mqtt pub --qos 1 test/crash/queue "queued ${n}"
    END

    # Twice, as the first start after a crash must leave the messages safe as well
    Kill tedge-broker
    All Retained Messages Should Be There
    Kill tedge-broker
    All Retained Messages Should Be There
    ${queued}=    Execute Command    ${SESSION} -C 3 -W 10    strip=${True}
    Should Be Equal    ${queued}    queued 1\nqueued 2\nqueued 3

The user of the broker owns its runtime directory
    ${others}=    Execute Command    find /run/tedge-broker ! -user tedge    strip=${True}
    Should Be Empty    ${others}
    ${logs}=    Execute Command    journalctl -u tedge-broker --no-pager -n 100
    Should Not Contain    ${logs}    go to disk directly


*** Keywords ***
Custom Setup
    Setup    connect=${False}
    ${active}=    Execute Command    systemctl is-active tedge-broker    ignore_exit_code=${True}    strip=${True}
    IF    "${active}" != "active"
        Execute Command    tedge config set mqtt.bridge.built_in true
        Execute Command    tedge broker use tedge-broker
    END
    Service Should Be Running    tedge-broker

Kill tedge-broker
    ${pid}=    Service Should Be Running    tedge-broker
    Execute Command    systemctl kill --signal KILL tedge-broker
    # RestartSec=5
    Wait Until Keyword Succeeds    30s    1s    tedge-broker Should Have Restarted    ${pid}

tedge-broker Should Have Restarted
    [Arguments]    ${old_pid}
    ${pid}=    Service Should Be Running    tedge-broker
    Should Not Be Equal    ${pid}    ${old_pid}
    Execute Command    tedge mqtt pub test/crash/ready ""

All Retained Messages Should Be There
    ${retained}=    Execute Command
    ...    tedge mqtt sub 'test/crash/retained/#' --retained-only --duration 2s --no-topic | sort
    ...    strip=${True}
    Should Be Equal    ${retained}    retained 1\nretained 2\nretained 3
