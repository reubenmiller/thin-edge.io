# Broker conformance suite

Black-box tests that hold `tedge-broker` (crate `crates/core/tedge_broker`) to
the behaviour of the reference brokers, nats-server and mosquitto. The tests
use only the official client libraries ([nats.go](https://github.com/nats-io/nats.go)
and [Eclipse Paho](https://github.com/eclipse/paho.mqtt.golang)) and talk to a
broker process over TCP, so the same test runs unchanged against every broker.

A feature counts as compatible when its tests pass against the reference broker
first and then against tedge-broker. CI runs the suite on every change to the
broker (see `.github/workflows/broker-conformance.yml`) and weekly against the
latest nats-server and client libraries, so upstream drift shows up as a red run.

## Running it locally

You need Go (the version in `go.mod`), and the brokers to test:

- tedge-broker: build `tedge` and point a symlink named `tedge-broker` at it.
  The multi-call binary picks the broker from that name.
- nats-server: a release binary from <https://github.com/nats-io/nats-server/releases>
  (CI pins 2.15.3).
- mosquitto: from your distribution (`apt install mosquitto`, `brew install mosquitto`).
  Only the MQTT tiers run against it.

```sh
# from the repository root
cargo build -p tedge
ln -sf "$PWD/target/debug/tedge" target/debug/tedge-broker

cd tests/broker-conformance
./run.sh tedge-broker ../../target/debug/tedge-broker
./run.sh nats /path/to/nats-server
./run.sh mosquitto "$(command -v mosquitto)"
```

`run.sh` writes `results/<kind>.json` (`go test -json` output) and a Markdown
summary per tier, and exits non-zero when a test failed. The same thing by hand:

```sh
BROKER_KIND=tedge-broker BROKER_BIN=$PWD/../../target/debug/tedge-broker \
  go test -count=1 -v -run 'TestMQTT_' .
```

Each test run starts its broker on free ports on 127.0.0.1 in a temporary
directory, so it does not touch a broker already running on the machine. Tests
that restart or reconfigure a broker start their own. When the run fails, the
broker's directory (configuration, store and `broker.log`) is kept and its path
printed.

`go test ./...` without `BROKER_KIND` runs only the harness's self-tests.

### Environment

| Variable | Meaning |
|---|---|
| `BROKER_KIND` | `nats`, `mosquitto`, `tedge-broker` or `mqtt-cmd` (required). `cats`, the suite's old name for tedge-broker, still works. |
| `BROKER_BIN` | Path to the broker binary (required). For tedge-broker, a symlink named `tedge-broker` to `tedge`. |
| `BROKER_TIERS` | Comma-separated tiers to run instead of the kind's defaults, e.g. `core,js`. An unknown tier is an error. |
| `BROKER_STRICT` | `1` turns the relaxed checks for known reference deviations (below) back into failures. |
| `BROKER_ARGS` | For `mqtt-cmd`: the broker's arguments; `{mqtt_port}` and `{store}` are substituted. |
| `BROKER_NATS_BIN` | nats-server, run as the hub of the `leaf` tier when the broker under test is not nats-server. Defaults to `nats-server` on `PATH`; without one, the tier is skipped, or fails when `CI=true`. |
| `GO_TEST_FLAGS`, `GO_TEST_TIMEOUT` | `run.sh` only: extra `go test` flags (e.g. `-run MQTT -v`) and the timeout (default `15m`). |

The `CATS_BROKER_KIND`, `CATS_BROKER_BIN`, `CATS_TIERS` and `CATS_BROKER_ARGS`
names of the original suite are accepted as fallbacks.

nats-server and tedge-broker get the same generated nats-server style
configuration file (`listen`, `jetstream { store_dir }`, `mqtt { listen }`);
mosquitto gets a listener with persistence on.

## Tiers

Tests are grouped into tiers by feature; each test starts with
`requireTier(t, "<tier>")` and its name with the tier's prefix.

| Tier | Prefix | Default kinds | What it covers |
|---|---|---|---|
| `core` | `TestCore_` | nats, tedge-broker | pub/sub, wildcards, queue groups, request/reply, headers, no responders, large payloads |
| `js` | `TestJS_` | nats, tedge-broker | JetStream streams and consumers |
| `js-restart` | `TestJSRestart_` | nats, tedge-broker | streams and consumer positions survive a restart and a crash |
| `kv` | `TestKV_` | nats, tedge-broker | key/value buckets |
| `interop` | `TestInterop_` | nats, tedge-broker | MQTT and NATS share one namespace; streams store MQTT publishes |
| `secure` | `TestSecure_` | nats, tedge-broker | TLS, client certificates, users, tokens, permissions |
| `mqtt` | `TestMQTT_` | all | MQTT 3.1.1 QoS 0/1/2, retained, persistent sessions, wills |
| `mqtt-restart` | `TestMQTTRestart_` | all | acknowledged QoS 1 messages and retained messages survive a crash |
| `mqtt-flow` | `TestMQTTFlow_` | all | a slow subscriber slows the publisher instead of losing messages |
| `robust` | `TestRobust_` | nats, tedge-broker | a NATS client sending garbage, oversized or unfinished operations, or not reading, loses only its own connection; `max_connections`, reserved subjects |
| `mqtt-robust` | `TestMQTTRobust_` | all | an MQTT client sending malformed or unfinished packets loses only its own connection |
| `mqtt5` | `TestMQTT5_` | mosquitto, tedge-broker | MQTT 5: properties, reason codes, session and message expiry, topic aliases, flow control, subscription options and identifiers, shared subscriptions, will delay, MQTT 5 properties as NATS headers (tedge-broker only, it needs NATS) |
| `leaf` | `TestLeaf_` | nats, tedge-broker | the broker as a leaf node of a nats-server hub: interest both ways, queue groups, deny lists, hub permissions, a stalled hub, reconnect, TLS, credentials, JetStream domain |

`go test -run Harness_ListTiers -v .` prints the registry.

### Adding a tier

A tier is one new `<tier>_test.go` file; nothing else needs editing. Register
the tier in an `init` function and start every test with `requireTier`:

```go
package conformance

func init() {
	RegisterTier(Tier{
		Name:        "websocket",
		Prefix:      "TestWebsocket_",
		Kinds:       NATSKinds,  // or MQTTKinds, or a list of Kind* constants
		UsesMQTT:    false,      // true if the tests need the default MQTT listener
		Description: "NATS and MQTT over websockets",
	})
}

func TestWebsocket_Connect(t *testing.T) {
	requireTier(t, "websocket")
	b := startBroker(t, "websocket { listen: ... }", "") // a broker with extra settings
	// ...
}
```

`RegisterTier` panics on a duplicate name or an overlapping prefix, and
`TestHarness_EveryTestIsInItsTier` fails when a test's `requireTier` does not
match its prefix. Write the test against the reference broker first: it has to
pass there before it says anything about tedge-broker. If nats-server lacks the
feature (MQTT 5, for example), list only the kinds that have it, such as
`[]string{KindMosquitto, KindTedgeBroker}`.

### Known reference deviations

Where tedge-broker promises more than a reference broker, the check is relaxed
for that reference only, with `knownDeviation` or `skipKnownDeviation` and the
reason, which the test log shows. Where a later release of the reference fixed
it, `knownDeviationBefore` and `skipKnownDeviationBefore` relax the check only
for the releases before the fix (read from `mosquitto -h` or
`nats-server --version`), so newer references are held to it. The summary of
`cmd/summary` lists the tests that relaxed or skipped a check. tedge-broker
always runs every check. Currently:

| Test | Reference | Why |
|---|---|---|
| `TestMQTTRestart_OfflineQueueSurvivesCrash`, `TestMQTTRestart_RetainedSurvivesCrash` | mosquitto | it writes its persistence file only on autosave or shutdown, so a crash loses what was acknowledged since |
| `TestMQTT_TopicsWithSpaces` | nats-server | it refuses topics with spaces |
| `TestMQTTRobust_TopicsWithTooManyLevelsAreRefused` | nats-server | it has no limit; skipped |
| `TestMQTTRestart_RetainedSurvivesCrash` (the cleared topic) | nats-server | a retained message cleared just before a crash can come back |
| `TestMQTTFlow_SlowSubscriberLosesNothing` | mosquitto | it drops QoS 1 messages beyond `max_queued_messages` (1000) for a slow subscriber |
| `TestMQTT5_SessionAndPropertiesSurviveACrash` | mosquitto | as for the `mqtt-restart` tier: a crash loses what was acknowledged since the last autosave |
| `TestExternalListener_*` with `bind_interface` | mosquitto before 2.0.21 (Ubuntu 24.04 has 2.0.18) | on an interface whose only IPv6 address is link-local (as on GitHub's runners), bind fails with "Invalid argument" ([mosquitto #2696](https://github.com/eclipse-mosquitto/mosquitto/issues/2696)); the listener is opened for IPv4 only (`socket_domain ipv4`), which the tests use |
| `TestMQTT5_SharedSubscriptionErrors` | mosquitto before 2.1.0 | it does not treat No Local on a shared subscription as a protocol error (MQTT-3.8.3-4); skipped |
| `TestMQTTPasswd_HashedPasswords` (alice) | mosquitto before 2.1.0 | it reads only 12 byte password salts, not the 64 byte salts of `mosquitto_passwd` 2.1, so alice can not log in; the 2.0 hashes are checked |

`BROKER_STRICT=1` enforces these checks against the references too.

## Other tools

`cmd/loadgen` puts a broker into a known state (connections, subscriptions, a
filled stream) or measures throughput, for footprint measurements.
`cmd/summary` turns `go test -json` output into the per-tier table used by
`run.sh` and CI.
