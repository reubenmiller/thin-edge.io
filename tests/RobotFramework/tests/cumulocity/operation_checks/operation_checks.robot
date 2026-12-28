*** Settings ***
Documentation       The programs listed in c8y.operations.checks are asked to accept each operation
...                 before the mapper acts on it.

Resource            ../../../resources/common.resource
Library             Cumulocity
Library             ThinEdgeIO

Suite Setup         Custom Setup
Test Setup          Set Managed Object    ${DEVICE_SN}
Test Teardown       Get Logs

Test Tags           theme:c8y    theme:operation    theme:security


*** Test Cases ***
Runs an operation accepted by all the checks
    Use Operation Checks    refuse_forbidden,accept
    ${operation}=    Cumulocity.Create Operation
    ...    description=echo helloworld
    ...    fragments={"c8y_Command":{"text":"echo helloworld"}}
    Operation Should Be SUCCESSFUL    ${operation}
    Should Be Equal    ${operation.to_json()["c8y_Command"]["result"]}    helloworld\n

    ${messages}=    Should Have MQTT Messages    test/operation-check    minimum=1    maximum=1
    ${input}=    Evaluate    json.loads($messages[0])    modules=json
    Should Be Equal As Integers    ${input["version"]}    1
    Should Be Equal    ${input["device"]}    ${DEVICE_SN}
    Should Be Equal    ${input["name"]}    c8y_Command
    Should Be Equal    ${input["operation"]["c8y_Command"]["text"]}    echo helloworld

Fails an operation refused by one of the checks without running it
    Use Operation Checks    accept,refuse_forbidden
    ${operation}=    Cumulocity.Create Operation
    ...    description=forbidden command
    ...    fragments={"c8y_Command":{"text":"tedge mqtt pub test/forbidden executed"}}
    Operation Should Be FAILED    ${operation}    failure_reason=^Found the word "forbidden"$
    Refusal Should Be Reported    c8y_Command    Found the word "forbidden"
    Should Not Have MQTT Messages    test/forbidden
    Should Not Have MQTT Messages    te/device/main///cmd/shell_execute/+    message_contains=forbidden

Fails an operation received as SmartREST when it is refused
    [Documentation]    Cumulocity sends the remote access operations as SmartREST only
    Use Operation Checks    refuse_all
    ${operation}=    Cumulocity.Create Operation
    ...    description=remote access
    ...    fragments={"c8y_RemoteAccessConnect":{"hostname":"127.0.0.1","port":22,"connectionKey":"test"}}
    Operation Should Be FAILED    ${operation}    failure_reason=^Nothing is accepted$
    Refusal Should Be Reported    c8y_RemoteAccessConnect    Nothing is accepted

Fails a refused operation of a child device
    Use Operation Checks    refuse_all
    Set Managed Object    ${CHILD_XID}
    ${operation}=    Cumulocity.Create Operation
    ...    description=restart child device
    ...    fragments={"c8y_Restart":{}}
    Operation Should Be FAILED    ${operation}    failure_reason=^Nothing is accepted$
    Refusal Should Be Reported    c8y_Restart    Nothing is accepted
    Should Not Have MQTT Messages    te/device/child01///cmd/restart/+

Refuses the operations when a check is not installed
    Use Operation Checks    accept,not_installed
    ${operation}=    Cumulocity.Create Operation
    ...    description=echo helloworld
    ...    fragments={"c8y_Command":{"text":"echo helloworld"}}
    Operation Should Be FAILED    ${operation}    failure_reason=^Operation check 'not_installed' failed: .*

Refuses an operation when a check does not answer in time
    Execute Command    tedge config set c8y.operations.check_timeout 2s
    Use Operation Checks    no_answer
    ${operation}=    Cumulocity.Create Operation
    ...    description=echo helloworld
    ...    fragments={"c8y_Command":{"text":"echo helloworld"}}
    Operation Should Be FAILED
    ...    ${operation}
    ...    failure_reason=^Operation check 'no_answer' failed: no answer within 2s$
    [Teardown]    Run Keywords
    ...    Execute Command    tedge config unset c8y.operations.check_timeout
    ...    AND    Get Logs


*** Keywords ***
Custom Setup
    ${DEVICE_SN}=    Setup
    VAR    ${DEVICE_SN}=    ${DEVICE_SN}    scope=SUITE
    VAR    ${CHILD_XID}=    ${DEVICE_SN}:device:child01    scope=SUITE
    Device Should Exist    ${DEVICE_SN}

    FOR    ${check}    IN    accept    refuse_forbidden    refuse_all    no_answer
        Transfer To Device    ${CURDIR}/${check}    /usr/share/tedge/operation-checks/${check}
        Execute Command    chmod 755 /usr/share/tedge/operation-checks/${check}
    END

    Execute Command    tedge mqtt pub --retain te/device/child01// '{"@type":"child-device"}'
    Execute Command    tedge mqtt pub --retain te/device/child01///cmd/restart '{}'
    Device Should Exist    ${CHILD_XID}
    Set Managed Object    ${CHILD_XID}
    Should Contain Supported Operations    c8y_Restart

Use Operation Checks
    [Arguments]    ${checks}
    Execute Command    tedge config set c8y.operations.checks ${checks}
    Restart Service    tedge-mapper-c8y
    Service Health Status Should Be Up    tedge-mapper-c8y

Refusal Should Be Reported
    [Arguments]    ${operation}    ${reason}
    Device Should Have Event/s
    ...    type=operation_refused
    ...    expected_text=^Refused ${operation} operation: ${reason}$
    ...    minimum=1
    ...    maximum=1
    Device Should Have Alarm/s
    ...    type=operation_refused_${operation}
    ...    expected_text=^Refused ${operation} operation: ${reason}
    ...    minimum=1
    ...    maximum=1
