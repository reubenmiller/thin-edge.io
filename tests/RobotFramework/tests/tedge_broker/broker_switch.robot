*** Settings ***
Documentation       Switching the local MQTT broker between mosquitto and tedge-broker
...                 with `tedge broker use`: the retained messages (the device's state,
...                 such as child device registrations) and the cloud connection carry over.

Resource            ../../resources/common.resource
Library             Cumulocity
Library             ThinEdgeIO

Suite Setup         Custom Setup
Suite Teardown      Get Suite Logs

Test Tags           theme:mqtt    theme:tedge-broker


*** Test Cases ***
Switch from mosquitto to tedge-broker
    ${status}=    Execute Command    tedge broker status
    Should Contain    ${status}    MQTT broker: mosquitto

    # State that only the old broker holds, published by a "child device"
    Execute Command
    ...    tedge mqtt pub --retain 'te/device/${CHILD_SN}//' '{"@type":"child-device","@id":"${CHILD_SN}","name":"${CHILD_SN}"}'
    Execute Command    tedge mqtt pub --retain 'te/device/${CHILD_SN}///twin/location' '{"room":"1"}'
    Cumulocity.Device Should Exist    ${CHILD_SN}

    ${output}=    Execute Command    tedge broker use tedge-broker    stdout=${False}    stderr=${True}
    # Clients that connect over TLS (as the test images set up) keep doing so
    ${client_port}=    Execute Command    tedge config get mqtt.client.port    strip=${True}
    IF    "${client_port}" == "8883"
        Should Contain    ${output}    Serving mosquitto's listener on port 8883
        Execute Command    tedge config get broker.mqtt.listener.key_file
    END

    Service Should Be Running    tedge-broker
    Service Should Be Stopped    mosquitto
    ${status}=    Execute Command    tedge broker status
    Should Contain    ${status}    MQTT broker: tedge-broker

    Should Have Retained MQTT Messages    te/device/${CHILD_SN}//    message_contains="@id":"${CHILD_SN}"
    Should Have Retained MQTT Messages    te/device/${CHILD_SN}///twin/location    message_contains="room":"1"
    # The backup of the retained messages is kept
    Execute Command    ls /var/tedge/broker-retained-*.jsonl

    # The cloud connection works through tedge-broker
    Execute Command    tedge connect c8y --test
    Execute Command    tedge mqtt pub 'te/device/${CHILD_SN}///m/environment' '{"temperature":21}'
    Cumulocity.Device Should Exist    ${CHILD_SN}
    Cumulocity.Device Should Have Measurements    type=environment    minimum=1

Using the broker in use again changes nothing
    ${output}=    Execute Command    tedge broker use tedge-broker    stdout=${False}    stderr=${True}
    Should Contain    ${output}    tedge-broker is already the MQTT broker
    Service Should Be Running    tedge-broker

Switch back from tedge-broker to mosquitto
    Execute Command    tedge mqtt pub --retain 'te/device/${CHILD_SN}///twin/firmware' '{"version":"2"}'

    Execute Command    tedge broker use mosquitto

    Service Should Be Running    mosquitto
    Service Should Be Stopped    tedge-broker
    Should Have Retained MQTT Messages    te/device/${CHILD_SN}//    message_contains="@id":"${CHILD_SN}"
    Should Have Retained MQTT Messages    te/device/${CHILD_SN}///twin/firmware    message_contains="version":"2"

    Execute Command    tedge connect c8y --test
    Execute Command    tedge mqtt pub 'te/device/${CHILD_SN}///m/environment2' '{"temperature":22}'
    Cumulocity.Set Device    ${CHILD_SN}
    Cumulocity.Device Should Have Measurements    type=environment2    minimum=1

Switching to tedge-broker is refused when it would not serve the clients
    # The clients connect to a port that neither broker serves
    ${port}=    Execute Command    tedge config get mqtt.client.port    strip=${True}
    Execute Command    tedge config set mqtt.client.port 18884
    ${output}=    Execute Command
    ...    tedge broker use tedge-broker
    ...    exp_exit_code=!0
    ...    stdout=${False}
    ...    stderr=${True}
    Should Contain    ${output}    tedge-broker would not serve thin-edge.io's MQTT clients
    Should Contain    ${output}    broker.mqtt.listener.bind.port
    Service Should Be Running    mosquitto
    Service Should Be Stopped    tedge-broker
    [Teardown]    Execute Command    tedge config set mqtt.client.port ${port}

Switching to tedge-broker is refused when clients could do more than with mosquitto
    # For the last listener of the file, without restarting mosquitto
    Execute Command    echo 'acl_file /etc/mosquitto/acl' >> /etc/tedge/mosquitto-conf/tedge-mosquitto.conf
    ${output}=    Execute Command
    ...    tedge broker use tedge-broker
    ...    exp_exit_code=!0
    ...    stdout=${False}
    ...    stderr=${True}
    Should Contain    ${output}    : acl_file /etc/mosquitto/acl
    Should Contain    ${output}    --allow-wider-access
    Service Should Be Running    mosquitto
    Service Should Be Stopped    tedge-broker
    [Teardown]    Execute Command    sed -i '/^acl_file/d' /etc/tedge/mosquitto-conf/tedge-mosquitto.conf

A switch that loses its output is not left halfway
    Execute Command    bash -c 'tedge broker use tedge-broker 2> >(head -1 >/dev/null)'
    Service Should Be Running    tedge-broker
    Service Should Be Stopped    mosquitto
    Should Have Retained MQTT Messages    te/device/${CHILD_SN}//    message_contains="@id":"${CHILD_SN}"
    [Teardown]    Execute Command    tedge broker use mosquitto

Switching to tedge-broker needs the built-in bridge
    Execute Command    tedge config set mqtt.bridge.built_in false
    ${output}=    Execute Command
    ...    tedge broker use tedge-broker
    ...    exp_exit_code=!0
    ...    stdout=${False}
    ...    stderr=${True}
    Should Contain    ${output}    tedge-broker does not support the mosquitto bridge
    Service Should Be Running    mosquitto
    [Teardown]    Execute Command    tedge config set mqtt.bridge.built_in true


*** Keywords ***
Custom Setup
    ${DEVICE_SN}=    Setup
    Set Suite Variable    $DEVICE_SN
    ${CHILD_SN}=    Get Random Name
    Set Suite Variable    $CHILD_SN
    Device Should Exist    ${DEVICE_SN}
