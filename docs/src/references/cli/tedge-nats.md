---
title: "tedge nats"
tags: [Reference, CLI, NATS]
sidebar_position: 10
---

# The tedge nats command

`tedge nats` publishes, subscribes, sends requests and replays streams over the NATS client protocol,
against [tedge-broker](../../operate/tedge-broker/index.md) or any NATS server.
See [using NATS and JetStream](../../operate/tedge-broker/nats.md) for examples.

```text command="tedge nats --help" title="tedge nats"
Publish, subscribe, send requests and replay streams over NATS

Usage: tedge nats [OPTIONS] <COMMAND>

Commands:
  pub       Publish a message on a subject
  sub       Subscribe to a subject, which may hold the wildcards * and >
  req       Send a request and print the first reply
  replay    Replay the messages a JetStream stream holds on a subject
  stream    Manage JetStream streams, which keep the messages on their subjects for replay
  consumer  Manage durable consumers, which hand out a stream's messages until acknowledged
  help      Print this message or the help of the given subcommand(s)

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```

## Pub

```text command="tedge nats pub --help" title="tedge nats pub"
Publish a message on a subject

Usage: tedge nats pub [OPTIONS] <SUBJECT> <MESSAGE>

Arguments:
  <SUBJECT>
          Subject to publish on, such as te.device.main.m.env

  <MESSAGE>
          Message to publish

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -H, --header <HEADERS>
          Header to add, as Name:value (repeatable)

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --reply <REPLY>
          Reply subject

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --ack
          Wait for the JetStream stream to store the message, print the stream and sequence number, and fail if the stream rejects it. On whenever a Nats-* header is given without --reply

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --base64
          Decode the message from base64 before publishing

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --repeat <REPEAT>
          Repeat the message

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --sleep <SLEEP>
          Pause between repeated messages (e.g., 60s, 1h)
          
          [default: 1s]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```

## Sub

```text command="tedge nats sub --help" title="tedge nats sub"
Subscribe to a subject, which may hold the wildcards * and >

Usage: tedge nats sub [OPTIONS] <SUBJECT>

Arguments:
  <SUBJECT>
          Subject to subscribe to, such as te.device.*.m.>

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

      --queue <QUEUE>
          Share the messages with the other members of this queue group

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --no-subject
          Do not print the message subjects

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --show-headers
          Print message headers

      --base64
          Print payloads in base64

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

  -W, --duration <DURATION>
          Exit after this duration (e.g., 60s, 1h)

  -C, --count <COUNT>
          Exit after receiving this many messages

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```

## Req

```text command="tedge nats req --help" title="tedge nats req"
Send a request and print the first reply

Usage: tedge nats req [OPTIONS] <SUBJECT> <MESSAGE>

Arguments:
  <SUBJECT>
          Subject to send the request to

  <MESSAGE>
          Request payload

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -H, --header <HEADERS>
          Header to add, as Name:value (repeatable)

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --base64-request
          Decode the request from base64 before sending it

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --timeout <TIMEOUT>
          Give up waiting for a reply after this duration
          
          [default: 5s]

      --no-subject
          Do not print the message subjects

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --show-headers
          Print message headers

      --base64
          Print payloads in base64

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```

## Replay

```text command="tedge nats replay --help" title="tedge nats replay"
Replay the messages a JetStream stream holds on a subject

Replays from the first stored message unless told otherwise, and exits at the end of the stream unless --follow is given.

Usage: tedge nats replay [OPTIONS] <SUBJECT>

Arguments:
  <SUBJECT>
          Subject to replay, which may hold wildcards, such as te.device.child1.>

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --stream <STREAM>
          Stream to replay from; found from the subject if not given

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --since <SINCE>
          Start with messages stored since this time: a duration back from now (e.g., 1h, 30m) or an RFC 3339 time

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --seq <SEQ>
          Start at this stream sequence number

      --last
          Only the last stored message

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --last-per-subject
          Only the last stored message of each subject

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

  -f, --follow
          Keep waiting for new messages at the end of the stream

  -C, --count <COUNT>
          Exit after this many messages

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

      --show-seq
          Print each message's stream sequence number and time

      --no-subject
          Do not print the message subjects

      --show-headers
          Print message headers

      --base64
          Print payloads in base64

  -h, --help
          Print help (see a summary with '-h')
```

## Stream

```text command="tedge nats stream --help" title="tedge nats stream"
Manage JetStream streams, which keep the messages on their subjects for replay

Usage: tedge nats stream [OPTIONS] <COMMAND>

Commands:
  add    Create a stream that keeps the messages published on its subjects
  ls     List the streams with their message counts and sizes
  info   Show a stream's settings and what it holds
  edit   Change some of a stream's settings and keep the others
  purge  Delete the messages a stream holds, and keep the stream
  rm     Delete a stream and all its messages
  help   Print this message or the help of the given subcommand(s)

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```

## Consumer

```text command="tedge nats consumer --help" title="tedge nats consumer"
Manage durable consumers, which hand out a stream's messages until acknowledged

Usage: tedge nats consumer [OPTIONS] <COMMAND>

Commands:
  add   Create a durable consumer of a stream
  ls    List the consumers of a stream
  info  Show a consumer's settings and progress
  next  Take the next messages from a consumer, print them and acknowledge them
  rm    Delete a consumer; the stream's messages are kept
  help  Print this message or the help of the given subcommand(s)

Options:
      --config-dir <CONFIG_DIR>
          [env: TEDGE_CONFIG_DIR, default: /etc/tedge]

  -s, --server <SERVER>
          Server URL: nats://host:port, or tls://host:port for TLS [default: from broker.nats.client.host and broker.nats.client.port]
          
          [env: NATS_URL=]

      --debug
          Turn-on the DEBUG log level.
          
          If off only reports ERROR, WARN, and INFO, if on also reports DEBUG

      --user <USER>
          User name [default: broker.nats.client.auth.username]
          
          [env: NATS_USER=]

      --log-level <LOG_LEVEL>
          Configures the logging level.
          
          One of error/warn/info/debug/trace. Logs with verbosity lower or equal to the selected level will be printed, i.e. warn prints ERROR and WARN logs and trace prints logs of all levels.
          
          Overrides `--debug`

      --password <PASSWORD>
          Password of the user [default: read from broker.nats.client.auth.password_file]
          
          [env: NATS_PASSWORD]

      --token <TOKEN>
          Authentication token [default: read from broker.nats.client.auth.token_file]
          
          [env: NATS_TOKEN]

      --ca-file <CA_FILE>
          CA certificates (PEM) to verify the server's certificate; needed for TLS [default: broker.nats.client.auth.ca_file]

      --cert-file <CERT_FILE>
          Client certificate (PEM), for servers that verify clients [default: broker.nats.client.auth.cert_file]

      --key-file <KEY_FILE>
          Private key (PEM) of the client certificate [default: broker.nats.client.auth.key_file]

      --connection-timeout <CONNECTION_TIMEOUT>
          Give up connecting to the server after this duration (e.g., 10s, 500ms)
          
          [default: 10s]

  -h, --help
          Print help (see a summary with '-h')
```
