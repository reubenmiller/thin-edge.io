# Fuzzing tedge-broker

[cargo-fuzz](https://rust-fuzz.github.io/book/cargo-fuzz.html) targets for
everything tedge-broker reads from a client, a configuration file or its state
directory. The targets call the entry points in `src/fuzzing.rs`, which the
`fuzzing` feature of `tedge_broker` builds; tedge never enables it.

| Target | Input |
|---|---|
| `nats_protocol` | NATS client operations (`CONNECT`, `PUB`, `HPUB`, `SUB`, `UNSUB`, `PING`, `PONG`), split into reads of any size |
| `mqtt_packets` | MQTT 3.1.1 and 3.1 packets, split into reads of any size; a decoded PUBLISH must encode back to itself |
| `mqtt_topics` | MQTT topic names and filters mapped to NATS subjects; a topic must survive the round trip |
| `broker_config` | nats-server style configuration files, then authentication of the users they define |
| `tls_config` | the certificate, key and CA files of a `tls` block |
| `client_certificate` | a client certificate (DER), mapped to user names for `verify_and_map` |
| `mqtt_state` | the saved MQTT state (`mqtt.dat`) |
| `jetstream_api` | sequences of `$JS.API` requests, publishes to streams and `$JS.ACK` acks, handled by the JetStream engine with a store in a temporary directory, with restarts in between: every stream must come back |
| `store_recovery` | damaged state directories: segment files, `head.json`, stream and consumer configurations, the MQTT session queue and retained messages, and `mqtt.dat` |
| `session` | NATS and MQTT clients talking to one broker at once, with open, user and token configurations, and the MQTT state saved and loaded again |

A crash, a panic (including arithmetic overflow), an allocation above
256 MiB, more than 2 GiB of memory, or more than 20 seconds for one input
is a bug.

## Running

Needs a nightly toolchain and `cargo install cargo-fuzz`. Use tedge's
dependency versions:

```sh
cd crates/core/tedge_broker/fuzz
cp ../../../../Cargo.lock .
cargo +nightly fuzz run nats_protocol corpus/nats_protocol seeds/nats_protocol -- \
  -max_total_time=600 -malloc_limit_mb=256 -rss_limit_mb=2048 -timeout=20
```

The structured targets (`jetstream_api`, `store_recovery`, `session`,
`tls_config`) find more with `-len_control=0 -max_len=8192`: a sequence of
requests needs room from the start. `store_recovery` and `session` write
and sync files, so they run tens of inputs per second, not thousands; give
them longer.

`seeds/<target>` holds a seed corpus (well-formed protocol, packets,
configuration files, a certificate, and inputs kept from earlier runs) and
is read only; new inputs go to `corpus/<target>`, which git ignores.

A failing input is written to `artifacts/<target>/`. Reproduce it with:

```sh
cargo +nightly fuzz run <target> artifacts/<target>/crash-...
cargo +nightly fuzz fmt <target> artifacts/<target>/crash-...   # the structured input, readable
```

Fix the bug in the broker and add a unit test next to the code that
reproduces it, so the regression is caught by `cargo test` too.

## CI

`.github/workflows/broker-fuzz.yml` runs every target for 5 minutes every
night, continuing from the previous night's corpus, and for 30 seconds on
pull requests that change this directory. A failure uploads the input and
the log as the `fuzz-crash-<target>` artifact.
