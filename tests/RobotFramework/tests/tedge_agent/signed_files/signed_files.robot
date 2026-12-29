*** Settings ***
Documentation       The files used by an operation are refused unless they are signed,
...                 for the purposes listed in signature.required.

Resource            ../../../resources/common.resource
Library             ThinEdgeIO

Suite Setup         Custom Setup
Test Setup          Execute Command    rm -f /tmp/installed
Test Teardown       Get Logs

Test Tags           theme:tedge_agent    theme:security


*** Variables ***
${FILES_URL}    http://127.0.0.1:8000/te/v1/files/signed


*** Test Cases ***
Accepts unsigned files by default
    [Setup]    Require Signatures    ${EMPTY}
    FOR    ${operation}    IN    software_update    config_update    firmware_update
        Execute Command    rm -f /tmp/installed
        Run Operation    ${operation}    ${FILES_URL}/file    successful
        Installed File Should Be    content
    END

Refuses unsigned files
    [Setup]    Require Signatures    software,config,firmware
    FOR    ${operation}    IN    software_update    config_update    firmware_update
        ${command}=    Run Operation    ${operation}    ${FILES_URL}/file    failed
        Should Contain    ${command}    The file is not signed
        No File Should Be Installed
    END

Accepts files signed for their purpose
    [Setup]    Require Signatures    software,config,firmware
    FOR    ${purpose}    IN    software    config    firmware
        Execute Command    rm -f /tmp/installed
        ${url}=    Sign File    ${purpose}
        Run Operation    ${purpose}_update    ${url}    successful
        Installed File Should Be    content
    END

Refuses a file signed for another purpose
    [Setup]    Require Signatures    software
    ${url}=    Sign File    config
    ${command}=    Run Operation    software_update    ${url}    failed
    Should Contain    ${command}    not trusted for the purpose
    No File Should Be Installed

Refuses a file replaced after its signature
    [Setup]    Require Signatures    firmware
    ${url}=    Sign File    firmware
    Execute Command    echo modified >/tmp/modified && tedge http put /te/v1/files/signed/file --file /tmp/modified
    ${command}=    Run Operation    firmware_update    ${url}    failed
    Should Contain    ${command}    the file has been modified
    No File Should Be Installed
    [Teardown]    Run Keywords    Restore File    AND    Get Logs

Verifies any file with a command
    Sign File    software
    ${signer}=    Execute Command
    ...    tedge verify --purpose software --signature /root/file.sig /root/file
    ...    strip=${True}
    Should Be Equal    ${signer}    package-ci
    Execute Command
    ...    tedge verify --purpose config --signature /root/file.sig /root/file
    ...    exp_exit_code=1


*** Keywords ***
Custom Setup
    ${DEVICE_SN}=    Setup    register=${False}
    VAR    ${DEVICE_SN}=    ${DEVICE_SN}    scope=SUITE
    Transfer To Device    ${CURDIR}/record-plugin.sh    /etc/tedge/sm-plugins/record
    Transfer To Device    ${CURDIR}/firmware_update.toml    /etc/tedge/operations/
    Transfer To Device    ${CURDIR}/tedge-configuration-plugin.toml    /etc/tedge/plugins/
    Execute Command    chmod +x /etc/tedge/sm-plugins/record
    Execute Command    ssh-keygen -q -t ed25519 -N '' -C '' -f /root/ci
    Execute Command    install -d -m 755 /etc/tedge-trust
    Execute Command
    ...    cmd=(printf 'package-ci namespaces="tedge-software,tedge-config,tedge-firmware" '; cat /root/ci.pub) >/etc/tedge-trust/allowed_signers
    Execute Command    echo content >/root/file
    Restart Service    tedge-agent
    Service Health Status Should Be Up    tedge-agent
    Restore File

Require Signatures
    [Arguments]    ${purposes}
    Execute Command    rm -f /tmp/installed
    Execute Command    tedge config set signature.required "${purposes}"
    Restart Service    tedge-agent
    Service Health Status Should Be Up    tedge-agent

Restore File
    Execute Command    tedge http put /te/v1/files/signed/file --file /root/file

Sign File
    [Documentation]    Return the URL of the file with its signature for a purpose
    [Arguments]    ${purpose}
    Execute Command    rm -f /root/file.sig && ssh-keygen -Y sign -n tedge-${purpose} -f /root/ci /root/file
    ${signature}=    Execute Command
    ...    cmd=grep -v '^-----' /root/file.sig | tr -d '\\n=' | tr '+/' '-_'
    ...    strip=${True}
    RETURN    ${FILES_URL}/file#sshsig=${signature}

Run Operation
    [Documentation]    Run an operation using the file of a URL, and return its final state
    [Arguments]    ${operation}    ${url}    ${expected_status}
    ${start}=    Get Unix Timestamp
    VAR    &{payloads}=
    ...    software_update={"status":"init","updateList":[{"type":"record","modules":[{"name":"a","action":"install","url":"${url}"}]}]}
    ...    config_update={"status":"init","type":"app","remoteUrl":"${url}","serverUrl":"${url}"}
    ...    firmware_update={"status":"init","name":"a","version":"1","remoteUrl":"${url}"}
    VAR    ${topic}=    te/device/main///cmd/${operation}/robot-${start}
    Execute Command    cmd=tedge mqtt pub --retain ${topic} '${payloads}[${operation}]'
    ${messages}=    Should Have MQTT Messages
    ...    ${topic}
    ...    message_contains="status":"${expected_status}"
    ...    date_from=${start}
    Execute Command    tedge mqtt pub --retain ${topic} ''
    RETURN    ${messages[0]}

Installed File Should Be
    [Arguments]    ${expected}
    ${content}=    Execute Command    cat /tmp/installed    strip=${True}
    Should Be Equal    ${content}    ${expected}

No File Should Be Installed
    Execute Command    test ! -e /tmp/installed
