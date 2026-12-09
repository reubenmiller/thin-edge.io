# tedge_broker (experimental)

A message broker that speaks the [NATS client protocol](https://docs.nats.io/reference/reference-protocols/nats-protocol),
built into the `tedge` multi-call binary as `tedge-broker`.

This is a feasibility spike for replacing mosquitto with a NATS-compatible broker
that can later add JetStream-style persistence and replay, plus an MQTT bridge.
It currently supports core NATS only:

- `INFO`, `CONNECT`, `PUB`, `HPUB`, `SUB`, `UNSUB` (including auto-unsubscribe), `PING`/`PONG`
- `*` and `>` wildcards, queue groups, request/reply, headers
- no-responders status (`503`) for requests nobody is subscribed to
- disconnecting slow consumers and stale connections

Not implemented yet: the JetStream API, MQTT, authentication, TLS, monitoring.

The storage engine for JetStream-style streams is in `src/store/` but not yet
reachable from clients: append-only segment files with a CRC per record,
recovery that truncates a write cut short by a crash, `max_msgs`/`max_bytes`/`max_age`
limits, deletes, purge, and durable consumer state. `examples/store_tool.rs`
drives it for crash testing and benchmarks:

```sh
cargo run --release -p tedge_broker --example store_tool -- bench /tmp/s 1000 100000 128
```

## Running

```sh
tedge run tedge-broker --listen 127.0.0.1:4222
# or with a nats-server style configuration file (only listen/host/port/server_name/max_payload are read)
tedge run tedge-broker -c broker.conf
```

Any NATS client works against it, for example `nats sub '>'` and `nats pub te.demo hello` with the `nats` CLI.

## Design

- One tokio task per client connection, reading client operations and writing outbound messages.
  There is no separate writer task, which keeps idle connections small.
- Messages are routed by pushing a shared, reference-counted message into a bounded channel per subscriber connection.
  A client that lets that channel fill up is disconnected as a slow consumer.
- Subscriptions are kept in a trie of subject tokens (`sublist.rs`) with separate branches for `*` and `>`.
