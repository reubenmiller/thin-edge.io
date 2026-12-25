*** Settings ***
Documentation       Test parameterization


*** Variables ***
# Adapter settings
${DEVICE_ADAPTER}       %{DEVICE_ADAPTER=docker}
&{SSH_CONFIG}
...                     hostname=%{SSH_CONFIG_HOSTNAME= }
...                     username=%{SSH_CONFIG_USERNAME= }
...                     password=%{SSH_CONFIG_PASSWORD= }
...                     skip_bootstrap=False
...                     bootstrap_script=%{SSH_CONFIG_BOOTSTRAP_SCRIPT= }
...                     configpath=%{SSH_CONFIG_CONFIGPATH= }
&{DOCKER_CONFIG}
...                     image=%{DOCKER_CONFIG_IMAGE=debian-systemd}
...                     bootstrap_script=%{DOCKER_CONFIG_BOOTSTRAP_SCRIPT=/setup/bootstrap.sh}
&{LOCAL_CONFIG}         skip_bootstrap=False    bootstrap_script=%{LOCAL_CONFIG_BOOTSTRAP_SCRIPT= }

# Cumulocity settings
&{C8Y_CONFIG}
...                     host=%{C8Y_BASEURL= }
...                     mqtt=%{C8Y_MQTT= }
...                     tenant=%{C8Y_TENANT= }
...                     username=%{C8Y_USER= }
...                     password=%{C8Y_PASSWORD= }
...                     bootstrap_username=%{C8Y_BOOTSTRAP_USER=}
...                     bootstrap_password=%{C8Y_BOOTSTRAP_PASSWORD=}

# AWS settings
&{AWS_CONFIG}
...                     access_key_id=%{AWS_ACCESS_KEY_ID= }
...                     access_key=%{AWS_SECRET_ACCESS_KEY= }
...                     region=%{AWS_REGION= }


*** Keywords ***
MQTT Broker Is tedge-broker
    [Documentation]    Whether tedge-broker serves MQTT on the current device, in place of mosquitto
    ${state}=    Execute Command    systemctl is-active tedge-broker    ignore_exit_code=${True}    strip=${True}
    RETURN    ${{ "${state}" == "active" }}

Apply MQTT Broker Configuration
    [Documentation]    After a change to mosquitto's configuration and the MQTT client settings in tedge.toml:
    ...    restart mosquitto, or, where tedge-broker replaces it, make tedge-broker serve the
    ...    listener the clients use, as a user would (tedge broker use tedge-broker).
    ...    Some of these listeners require a client certificate, which tedge-broker's port for the
    ...    clients on the device does not: that has to be allowed.
    ${tedge_broker}=    MQTT Broker Is tedge-broker
    IF    ${tedge_broker}
        Execute Command    tedge broker use tedge-broker --allow-wider-access
    ELSE
        Restart Service    mosquitto
    END

Get MQTT Broker Log
    [Documentation]    The log of the MQTT broker (mosquitto or tedge-broker) since a Unix timestamp
    [Arguments]    ${since}
    ${log}=    Execute Command    journalctl -u mosquitto -u tedge-broker --since "@${since}" --no-pager
    RETURN    ${log}

MQTT Broker Should Have Accepted Client
    [Documentation]    The MQTT broker accepted a connection from the client with this id
    [Arguments]    ${client_id}
    ${tedge_broker}=    MQTT Broker Is tedge-broker
    IF    ${tedge_broker}
        Execute Command    journalctl -u tedge-broker --no-pager | grep -qF " as ${client_id} ("
    ELSE
        Execute Command    grep -q "Sending CONNACK to ${client_id}" /var/log/mosquitto/mosquitto.log
    END
