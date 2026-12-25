//! Entry points for the fuzz targets in `fuzz/`, built with the `fuzzing` feature
//!
//! Each function takes input as an untrusted client or a damaged file would
//! present it, and checks what the broker makes of it. Any panic, hang or
//! runaway allocation they run into is a bug in the broker.

use crate::auth::account::Accounts;
use crate::config::BrokerConfig;
use crate::config::TlsConfig;
use crate::protocol::encode_msg;
use crate::protocol::is_valid_publish_subject;
use crate::protocol::is_valid_subscribe_subject;
use crate::protocol::ClientOp;
use crate::protocol::Parser;
use crate::security::Authenticator;
use crate::security::Credentials;
use crate::security::Scope;
use crate::server::Broker;
use bytes::BytesMut;
use camino::Utf8Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;

pub use crate::jetstream::fuzzing::JetStreamHarness;
pub use crate::mqtt::fuzzing::packets as mqtt_packets;
pub use crate::mqtt::fuzzing::state_file as mqtt_state_file;
pub use crate::mqtt::fuzzing::topics as mqtt_topics;
pub use crate::store::StoreConfig;
pub use crate::store::StreamStore;

/// Parses NATS client operations from `data`, delivered in reads of a size
/// taken from its first byte, as a connection does
pub fn nats_protocol(data: &[u8]) {
    let Some((&first, data)) = data.split_first() else {
        return;
    };
    let max_payload = [
        16,
        1024,
        crate::config::DEFAULT_MAX_PAYLOAD,
        crate::config::MQTT_MAX_PAYLOAD,
    ][usize::from(first & 3)];
    let parser = Parser { max_payload };
    let read_size = usize::from(first >> 2) + 1;
    let mut buf = BytesMut::new();
    for read in data.chunks(read_size) {
        buf.extend_from_slice(read);
        loop {
            let before = buf.len();
            match parser.parse(&mut buf) {
                Ok(Some(op)) => {
                    assert!(buf.len() < before, "an operation was parsed from nothing");
                    check_op(&op, max_payload);
                }
                Ok(None) => {
                    assert_eq!(buf.len(), before, "an incomplete operation was consumed");
                    break;
                }
                // The connection is closed.
                Err(_) => return,
            }
        }
    }
}

fn check_op(op: &ClientOp, max_payload: usize) {
    match op {
        ClientOp::Pub(msg) => {
            assert!(is_valid_publish_subject(&msg.subject));
            assert!(msg
                .reply
                .as_ref()
                .is_none_or(|r| is_valid_publish_subject(r)));
            let size = msg.payload.len() + msg.headers.as_ref().map_or(0, |h| h.len());
            assert!(size <= max_payload);
            // Delivered as it came: the MSG line has the sizes of what follows it.
            let mut out = BytesMut::new();
            encode_msg(&mut out, msg, b"1", true);
            assert!(out.ends_with(b"\r\n"));
            assert!(out.len() > size);
        }
        ClientOp::Sub { subject, sid, .. } => {
            assert!(is_valid_subscribe_subject(subject));
            assert!(!sid.is_empty());
        }
        _ => {}
    }
}

/// Reads `text` as a broker configuration file and authenticates clients
/// against the users it defines
pub fn config(text: &str) {
    let Ok(config) = text.parse::<BrokerConfig>() else {
        return;
    };
    let map_certificates = config.tls.as_ref().is_some_and(|t| t.verify_and_map);
    let accounts = Accounts::new(&config).unwrap_or_else(|_| Accounts::single());
    check_auth(
        config.auth.as_ref(),
        config.no_auth_user.as_deref(),
        map_certificates,
        &accounts,
        Scope::Nats,
    );
    if let Some(mqtt) = &config.mqtt {
        let (auth, scope) = match &mqtt.auth {
            Some(auth) => (Some(auth), Scope::MqttOwn),
            None => (config.auth.as_ref(), Scope::Mqtt),
        };
        check_auth(
            auth,
            config.no_auth_user.as_deref(),
            false,
            &accounts,
            scope,
        );
    }
}

fn check_auth(
    config: Option<&crate::config::AuthConfig>,
    no_auth_user: Option<&str>,
    map_certificates: bool,
    accounts: &Arc<Accounts>,
    scope: Scope,
) {
    let Ok(auth) = Authenticator::new(config, no_auth_user, map_certificates, accounts, scope)
    else {
        return;
    };
    // Not paused: hashed passwords are checked on the blocking pool, under a timeout
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime can be built");
    let users = config.map(|c| c.users.as_slice()).unwrap_or_default();
    let names: Vec<String> = users.iter().map(|u| u.name.clone()).collect();
    let token = config.and_then(|c| c.token.as_deref());
    let mut attempts = vec![Credentials::default()];
    attempts.push(Credentials {
        token,
        ..Credentials::default()
    });
    for user in users {
        attempts.push(Credentials {
            user: Some(&user.name),
            password: user.password.as_deref(),
            ..Credentials::default()
        });
        attempts.push(Credentials {
            user: Some(&user.name),
            password: Some("not the password"),
            ..Credentials::default()
        });
    }
    attempts.push(Credentials {
        certificate: &names,
        ..Credentials::default()
    });
    for creds in &attempts {
        if let Ok(Some(user)) = runtime.block_on(auth.authenticate(creds)) {
            let rules = [&user.permissions.publish, &user.permissions.subscribe];
            let subjects = rules
                .iter()
                .flat_map(|r| r.allow.iter().flatten().chain(&r.deny))
                .map(String::as_bytes)
                .chain([&b"a"[..], b"a.b", b"*", b">", b"a.*", b"a.>"]);
            for subject in subjects {
                user.may_publish(subject);
                user.may_subscribe(subject);
            }
        }
    }
}

/// Takes `der` as a client certificate, for `verify_and_map`
pub fn certificate(der: &[u8]) {
    for name in crate::security::certificate_identities(der) {
        assert!(!name.is_empty());
    }
}

/// Loads a TLS configuration from certificate, key and CA files with these contents
pub fn tls_files(dir: &Utf8Path, cert: &[u8], key: &[u8], ca: Option<&[u8]>, map: bool) {
    let write = |name: &str, data: &[u8]| {
        let path = dir.join(name);
        std::fs::write(&path, data).expect("the fuzz target's directory is writable");
        path
    };
    let config = TlsConfig {
        cert_file: write("cert.pem", cert),
        key_file: write("key.pem", key),
        ca_file: ca.map(|ca| write("ca.pem", ca)),
        verify: ca.is_some(),
        verify_and_map: ca.is_some() && map,
        timeout: Duration::from_secs(1),
    };
    let _ = crate::security::Tls::load(&config);
}

/// Opens everything a broker reads from its state directory on start: the
/// JetStream streams and consumers, and the MQTT sessions, queues and
/// retained messages
pub fn open_state(dir: &Utf8Path) {
    if let Ok(js) = JetStreamHarness::open(dir) {
        js.close();
    }
    let runtime = runtime();
    runtime.block_on(async {
        let broker = Broker::with_security(BrokerConfig::default(), None, open_auth());
        let mqtt = crate::mqtt::fuzzing::start(broker, Some(dir), open_auth());
        mqtt.shutdown().await;
    });
}

/// A client of a [session]: NATS or MQTT
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Nats,
    Mqtt,
}

/// Serves clients that send these bytes, in this order, to one broker
/// configured by `config` (without TLS), with the MQTT state in `dir` if given
///
/// Each step is a client number, its protocol and what it sends. Time is
/// virtual: timers such as keep alive fire as soon as nothing else can run.
pub fn session(config: &str, dir: Option<&Utf8Path>, steps: &[(u8, Protocol, Vec<u8>)]) {
    let mut config: BrokerConfig = config.parse().unwrap_or_default();
    config.tls = None;
    config.jetstream = None;
    config.max_payload = config.max_payload.min(1 << 20);
    let mqtt_config = config.mqtt.take();
    let accounts = Accounts::new(&config).unwrap_or_else(|_| Accounts::single());
    let nats_auth = Authenticator::new(
        config.auth.as_ref(),
        config.no_auth_user.as_deref(),
        false,
        &accounts,
        Scope::Nats,
    )
    .unwrap_or_else(|_| open_auth());
    let (mqtt_auth, scope) = match mqtt_config.as_ref().and_then(|m| m.auth.as_ref()) {
        Some(auth) => (Some(auth), Scope::MqttOwn),
        None => (config.auth.as_ref(), Scope::Mqtt),
    };
    let mqtt_auth = Authenticator::new(
        mqtt_auth,
        config.no_auth_user.as_deref(),
        false,
        nats_auth.accounts(),
        scope,
    )
    .unwrap_or_else(|_| open_auth());
    let runtime = runtime();
    runtime.block_on(async move {
        let broker = Broker::with_security(config, None, nats_auth);
        let mqtt = crate::mqtt::fuzzing::start(broker.clone(), dir, mqtt_auth);
        let mut clients: Vec<Option<(Protocol, tokio::io::WriteHalf<tokio::io::DuplexStream>)>> =
            (0..8).map(|_| None).collect();
        let mut tasks = Vec::new();
        for (client, protocol, data) in steps {
            let slot = &mut clients[usize::from(*client) % 8];
            if slot.as_ref().is_some_and(|(p, _)| p != protocol) {
                if let Some((_, mut write)) = slot.take() {
                    let _ = write.shutdown().await;
                }
            }
            if slot.is_none() {
                let (local, mut remote) = tokio::io::duplex(16 * 1024);
                let (mut read, write) = tokio::io::split(local);
                tasks.push(tokio::spawn(async move {
                    let mut sink = vec![0; 16 * 1024];
                    while matches!(read.read(&mut sink).await, Ok(n) if n > 0) {}
                }));
                let server = match protocol {
                    Protocol::Nats => {
                        let id = broker.next_client_id();
                        let broker = broker.clone();
                        tokio::spawn(async move {
                            let auth = broker.auth().clone();
                            let certificate = vec!["CN=fuzz".to_string()];
                            broker
                                .serve_connection(
                                    &mut remote,
                                    "fuzz".to_string(),
                                    id,
                                    true,
                                    certificate,
                                    auth,
                                )
                                .await
                        })
                    }
                    Protocol::Mqtt => {
                        tokio::spawn(crate::mqtt::fuzzing::serve(mqtt.clone(), remote))
                    }
                };
                tasks.push(server);
                *slot = Some((*protocol, write));
            }
            if let Some((_, write)) = slot {
                if write.write_all(data).await.is_err() {
                    *slot = None;
                }
            }
            // Let the broker handle it before the next step.
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        for (_, mut write) in clients.into_iter().flatten() {
            let _ = write.shutdown().await;
        }
        for task in tasks {
            tokio::time::timeout(Duration::from_secs(600), task)
                .await
                .expect("a connection is still served ten minutes after its client left")
                .expect("a connection task panicked");
        }
        mqtt.shutdown().await;
        if let Some(dir) = dir {
            // What was saved must load again.
            let broker = Broker::with_security(BrokerConfig::default(), None, open_auth());
            let mqtt = crate::mqtt::fuzzing::start(broker, Some(dir), open_auth());
            mqtt.shutdown().await;
        }
    });
}

fn open_auth() -> Authenticator {
    Authenticator::new(None, None, false, &Accounts::single(), Scope::Nats)
        .expect("no users to check")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("a runtime can be built")
}
