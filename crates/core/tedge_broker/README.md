# tedge_broker (experimental)

A message broker that speaks the [NATS client protocol](https://docs.nats.io/reference/reference-protocols/nats-protocol),
built into the `tedge` multi-call binary as `tedge-broker`.

This is a feasibility spike for replacing mosquitto with a NATS-compatible broker
that has JetStream persistence and replay, and later an MQTT bridge. It supports:

- core NATS: `PUB`, `HPUB`, `SUB`, `UNSUB` (including auto-unsubscribe), `PING`/`PONG`,
  `*` and `>` wildcards, queue groups, request/reply, headers, no-responders
- JetStream (`$JS.API`): streams with `max_msgs`/`max_bytes`/`max_age`/`max_msgs_per_subject`
  limits, discard old or new, work-queue retention, dedupe by `Nats-Msg-Id`,
  `Nats-Expected-*` headers, purge (whole or by subject), message get and direct get
- consumers: durable and ephemeral, pull and push, every deliver policy,
  `explicit`/`all`/`none` acks, redelivery after `ack_wait`, idle heartbeats
- key/value buckets through the standard client libraries (they are built on the above)

Not implemented: MQTT, authentication, TLS, monitoring, mirrors and sources,
rollup headers, interest retention, flow control, object store, clustering.

Streams are stored under `store_dir` in `src/store/`'s format: append-only
segment files with a CRC per record, and recovery that truncates a write cut
short by a crash. `examples/store_tool.rs` drives the store on its own for
crash testing and benchmarks:

```sh
cargo run --release -p tedge_broker --example store_tool -- bench /tmp/s 1000 100000 128
```

## Running

```sh
tedge run tedge-broker --listen 127.0.0.1:4222
# or with a nats-server style configuration file
tedge run tedge-broker -c broker.conf
```

Any NATS client works against it, for example `nats sub '>'` and `nats pub te.demo hello` with the `nats` CLI.

Configuration file keys that are read: `listen`, `host`, `port`, `server_name`,
`max_payload`, and in a `jetstream { }` block `store_dir` and `sync_interval`
(`always`, or a duration such as `1s`; default `1s`). Other keys are logged and ignored.

```
listen: 127.0.0.1:4222
jetstream {
  store_dir: "/var/lib/tedge-broker"
  sync_interval: always
}
```

## Design

- One tokio task per client connection, reading client operations and writing outbound messages.
  There is no separate writer task, which keeps idle connections small.
- Messages are routed by pushing a shared, reference-counted message into a bounded channel per subscriber connection.
  A client that lets that channel fill up is disconnected as a slow consumer.
- Subscriptions are kept in a trie of subject tokens (`sublist.rs`) with separate branches for `*` and `>`.
- JetStream runs on one thread that owns every stream and consumer, so the
  stores need no locks. Connections hand it API requests, acks and publishes
  to stream subjects. It handles everything queued, syncs once if
  `sync_interval: always`, and then sends all the publish acks: one fsync
  covers many publishes.
- The broker reports nats-server version 2.11.0 in `INFO` because client
  libraries choose API variants by server version.
