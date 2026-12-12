//! Whether tedge-broker will serve the port that thin-edge.io's MQTT clients
//! connect to, and taking over mosquitto's TLS listener when it would not.
//!
//! thin-edge.io's MQTT clients connect to `mqtt.client.port`, over TLS when
//! `mqtt.client.auth.ca_file` or `ca_dir` is set. With mosquitto, the TLS
//! listener for them is a `listener` block in mosquitto's own configuration
//! (see the MQTT TLS configuration guide), which tedge-broker does not read: it
//! serves such a listener from `broker.mqtt.tls.*` in tedge.toml. Without this
//! check, a switch would leave every client unable to connect.

use anyhow::bail;
use anyhow::Context;
use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use tedge_config::TEdgeConfig;

/// A `listener` block of a mosquitto configuration file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct MosquittoListener {
    pub file: Utf8PathBuf,
    pub port: u16,
    /// The address or host name after the port; all interfaces without one
    pub address: Option<String>,
    pub certfile: Option<Utf8PathBuf>,
    pub keyfile: Option<Utf8PathBuf>,
    pub cafile: Option<Utf8PathBuf>,
    pub capath: Option<Utf8PathBuf>,
    pub require_certificate: bool,
}

/// The `listener` blocks of a mosquitto configuration file. Settings after a
/// `listener` line belong to it, up to the next one.
pub(super) fn parse_mosquitto_listeners(file: &Utf8Path, text: &str) -> Vec<MosquittoListener> {
    let mut listeners: Vec<MosquittoListener> = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let (Some(key), value) = (words.next(), words.next()) else {
            continue;
        };
        if key == "listener" {
            if let Some(port) = value.and_then(|v| v.parse().ok()) {
                listeners.push(MosquittoListener {
                    file: file.to_owned(),
                    port,
                    address: words.next().map(str::to_owned),
                    certfile: None,
                    keyfile: None,
                    cafile: None,
                    capath: None,
                    require_certificate: false,
                });
            }
            continue;
        }
        let (Some(listener), Some(value)) = (listeners.last_mut(), value) else {
            continue;
        };
        match key {
            "certfile" => listener.certfile = Some(value.into()),
            "keyfile" => listener.keyfile = Some(value.into()),
            "cafile" => listener.cafile = Some(value.into()),
            "capath" => listener.capath = Some(value.into()),
            "require_certificate" => listener.require_certificate = value == "true",
            _ => {}
        }
    }
    listeners
}

/// The mosquitto configuration files a thin-edge.io device uses
pub(super) fn mosquitto_config_files(config_dir: &Utf8Path) -> Vec<Utf8PathBuf> {
    let mut files = vec![Utf8PathBuf::from("/etc/mosquitto/mosquitto.conf")];
    for dir in [
        Utf8PathBuf::from("/etc/mosquitto/conf.d"),
        config_dir.join("mosquitto-conf"),
    ] {
        let Ok(entries) = dir.read_dir_utf8() else {
            continue;
        };
        let mut in_dir: Vec<_> = entries
            .flatten()
            .map(|e| e.path().to_owned())
            .filter(|p| p.extension() == Some("conf"))
            .collect();
        in_dir.sort();
        files.extend(in_dir);
    }
    files
}

pub(super) fn read_mosquitto_listeners(config_dir: &Utf8Path) -> Vec<MosquittoListener> {
    mosquitto_config_files(config_dir)
        .iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(file).ok()?;
            Some(parse_mosquitto_listeners(file, &text))
        })
        .flatten()
        .collect()
}

/// What tedge-broker needs so that thin-edge.io's clients can connect to it
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClientPort {
    /// tedge-broker serves the port as the clients expect
    Served,
    /// tedge-broker would serve it from `broker.mqtt.tls.*` set to this
    /// listener of mosquitto
    Import(MosquittoListener),
}

/// A listener tedge-broker serves from tedge.toml
struct Served {
    port: u16,
    tls: bool,
    needs_client_cert: bool,
    keys: &'static str,
}

fn served_by_tedge_broker(config: &TEdgeConfig) -> Vec<Served> {
    let mut served = vec![Served {
        port: config.mqtt.bind.port.get(),
        tls: false,
        needs_client_cert: false,
        keys: "mqtt.bind.port",
    }];
    let tls = &config.broker.mqtt.tls;
    if let (Some(port), Some(_), Some(_)) = (
        tls.bind.port.or_none(),
        tls.cert_file.or_none(),
        tls.key_file.or_none(),
    ) {
        served.push(Served {
            port: port.get(),
            tls: true,
            needs_client_cert: tls.ca_path.or_none().is_some(),
            keys: "broker.mqtt.tls.*",
        });
    }
    let external = &config.mqtt.external;
    if let Some(&port) = external.bind.port.or_none() {
        let tls = external.cert_file.or_none().is_some() && external.key_file.or_none().is_some();
        served.push(Served {
            port,
            tls,
            needs_client_cert: tls && external.ca_path.or_none().is_some(),
            keys: "mqtt.external.*",
        });
    }
    served
}

/// Whether tedge-broker, configured by tedge.toml, serves the port the clients
/// connect to (`mqtt.client.port`), in the way they connect (TLS or not, with a
/// client certificate or not). If not, a listener of mosquitto it could take
/// over, or why it cannot.
pub(super) fn check_client_port(
    config: &TEdgeConfig,
    mosquitto: &[MosquittoListener],
) -> anyhow::Result<ClientPort> {
    let port = config.mqtt.client.port.get();
    let auth = config.mqtt_client_auth_config();
    let tls = auth.ca_file.is_some() || auth.ca_dir.is_some();
    let has_cert = auth.client_cert.is_some();
    let how = if tls { "over TLS" } else { "without TLS" };

    if let Some(served) = served_by_tedge_broker(config)
        .into_iter()
        .find(|s| s.port == port)
    {
        if served.tls != tls {
            bail!(
                "thin-edge.io's MQTT clients connect to port {port} (mqtt.client.port) {how}, but tedge-broker \
                would serve that port ({}) {}",
                served.keys,
                if served.tls { "over TLS" } else { "without TLS" },
            );
        }
        if served.needs_client_cert && !has_cert {
            bail!(
                "tedge-broker would require a client certificate on port {port} ({}), but thin-edge.io's \
                MQTT clients have none: set mqtt.client.auth.cert_file and mqtt.client.auth.key_file",
                served.keys
            );
        }
        return Ok(ClientPort::Served);
    }

    let to_set =
        "Set broker.mqtt.tls.bind.port, broker.mqtt.tls.cert_file and broker.mqtt.tls.key_file \
        (and broker.mqtt.tls.ca_path to require client certificates) for a TLS listener, \
        or mqtt.client.port to mqtt.bind.port";
    let Some(listener) = mosquitto.iter().find(|l| l.port == port) else {
        bail!(
            "thin-edge.io's MQTT clients connect to port {port} (mqtt.client.port) {how}, which \
            tedge-broker would not serve. {to_set}"
        );
    };
    match (tls, &listener.certfile, &listener.keyfile) {
        (true, Some(_), Some(_)) => {}
        (true, _, _) => bail!(
            "thin-edge.io's MQTT clients connect to port {port} over TLS, but mosquitto's listener \
            on that port in {} has no certfile and keyfile. {to_set}",
            listener.file
        ),
        (false, _, _) => bail!(
            "thin-edge.io's MQTT clients connect to port {port} without TLS, to mosquitto's listener \
            in {}, which tedge-broker would not serve: set mqtt.bind.port to {port}, or mqtt.client.port \
            to mqtt.bind.port ({})",
            listener.file,
            config.mqtt.bind.port
        ),
    }
    if listener.require_certificate && listener.cafile.is_none() && listener.capath.is_none() {
        bail!(
            "mosquitto's listener on port {port} in {} requires client certificates but names no \
            cafile or capath. {to_set}",
            listener.file
        );
    }
    if listener.require_certificate && !has_cert {
        bail!(
            "mosquitto's listener on port {port} in {} requires client certificates, but thin-edge.io's \
            MQTT clients have none",
            listener.file
        );
    }
    if let Some(address) = &listener.address {
        if address.parse::<IpAddr>().is_err() {
            bail!(
                "mosquitto's listener on port {port} in {} binds to {address}, which is not an IP address. \
                {to_set}, and broker.mqtt.tls.bind.address",
                listener.file
            );
        }
    }
    Ok(ClientPort::Import(listener.clone()))
}

/// The tedge.toml settings that make tedge-broker serve a mosquitto TLS
/// listener, with the certificate files copied to `dir`
pub(super) struct ImportedListener {
    pub settings: Vec<(&'static str, String)>,
    pub copies: Vec<(Utf8PathBuf, Utf8PathBuf)>,
}

pub(super) fn import_plan(listener: &MosquittoListener, dir: &Utf8Path) -> ImportedListener {
    let address = listener
        .address
        .as_deref()
        .and_then(|a| a.parse::<IpAddr>().ok())
        // mosquitto listens on all interfaces without an address
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let mut copies = Vec::new();
    let mut settings = vec![
        ("broker.mqtt.tls.bind.port", listener.port.to_string()),
        ("broker.mqtt.tls.bind.address", address.to_string()),
    ];
    // Copies, which tedge-broker can read as the user of system.toml: mosquitto's are
    // usually readable by mosquitto only, and must stay so for a switch back.
    for (key, from, name) in [
        (
            "broker.mqtt.tls.cert_file",
            &listener.certfile,
            "server.crt",
        ),
        ("broker.mqtt.tls.key_file", &listener.keyfile, "server.key"),
    ] {
        if let Some(from) = from {
            let to = dir.join(name);
            settings.push((key, to.to_string()));
            copies.push((from.clone(), to));
        }
    }
    if listener.require_certificate {
        match (&listener.cafile, &listener.capath) {
            (Some(cafile), _) => {
                let to = dir.join("ca.crt");
                settings.push(("broker.mqtt.tls.ca_path", to.to_string()));
                copies.push((cafile.clone(), to));
            }
            // A directory of CA certificates, which are not secret
            (None, Some(capath)) => settings.push(("broker.mqtt.tls.ca_path", capath.to_string())),
            (None, None) => {}
        }
    }
    ImportedListener { settings, copies }
}

/// Copies the files of an imported listener, readable by `uid` and `gid` (the
/// private key by them only)
pub(super) fn copy_listener_files(
    plan: &ImportedListener,
    dir: &Utf8Path,
    owner: Option<(nix::unistd::Uid, nix::unistd::Gid)>,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {dir}"))?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    let chown = |path: &Utf8Path| -> anyhow::Result<()> {
        if let Some((uid, gid)) = owner {
            nix::unistd::chown(path.as_std_path(), Some(uid), Some(gid))
                .with_context(|| format!("changing the owner of {path}"))?;
        }
        Ok(())
    };
    chown(dir)?;
    for (from, to) in &plan.copies {
        let is_key = to.file_name() == Some("server.key");
        // Created with its final mode, so the key is never readable by others
        let mode = if is_key { 0o600 } else { 0o644 };
        let bytes = std::fs::read(from).with_context(|| format!("reading {from}"))?;
        let _ = std::fs::remove_file(to);
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(mode)
                .open(to)
                .with_context(|| format!("creating {to}"))?;
            file.write_all(&bytes)
                .with_context(|| format!("writing {to}"))?;
        }
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(mode))?;
        chown(to)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listener(port: u16) -> MosquittoListener {
        MosquittoListener {
            file: "/etc/mosquitto/conf.d/secure-listener.conf".into(),
            port,
            address: None,
            certfile: None,
            keyfile: None,
            cafile: None,
            capath: None,
            require_certificate: false,
        }
    }

    fn tls_listener(port: u16) -> MosquittoListener {
        MosquittoListener {
            certfile: Some("/etc/mosquitto/ca_certificates/server.crt".into()),
            keyfile: Some("/etc/mosquitto/ca_certificates/server.key".into()),
            cafile: Some("/etc/mosquitto/ca_certificates/ca.crt".into()),
            ..listener(port)
        }
    }

    #[test]
    fn listener_blocks_of_a_mosquitto_file_are_read() {
        let text = "\
# the guide's secure listener
listener 8883
listener_allow_anonymous true
require_certificate false
cafile   /etc/mosquitto/ca_certificates/ca.crt
certfile /etc/mosquitto/ca_certificates/server.crt
keyfile  /etc/mosquitto/ca_certificates/server.key

listener 1884 127.0.0.1
";
        let file = Utf8Path::new("/etc/mosquitto/conf.d/secure-listener.conf");
        assert_eq!(
            parse_mosquitto_listeners(file, text),
            vec![
                tls_listener(8883),
                MosquittoListener {
                    address: Some("127.0.0.1".into()),
                    ..listener(1884)
                }
            ]
        );
    }

    #[test]
    fn the_default_setup_needs_nothing() {
        let config = TEdgeConfig::load_toml_str("");
        assert_eq!(check_client_port(&config, &[]).unwrap(), ClientPort::Served);
    }

    #[test]
    fn a_tls_listener_of_mosquitto_is_taken_over() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.client.port = 8883\n\
             mqtt.client.auth.ca_file = \"/etc/mosquitto/ca_certificates/ca.crt\"\n",
        );
        let found = check_client_port(&config, &[listener(1884), tls_listener(8883)]).unwrap();
        assert_eq!(found, ClientPort::Import(tls_listener(8883)));

        let plan = import_plan(
            &tls_listener(8883),
            "/etc/tedge/device-local-certs/tedge-broker".into(),
        );
        assert_eq!(
            plan.settings,
            vec![
                ("broker.mqtt.tls.bind.port", "8883".to_string()),
                ("broker.mqtt.tls.bind.address", "0.0.0.0".to_string()),
                (
                    "broker.mqtt.tls.cert_file",
                    "/etc/tedge/device-local-certs/tedge-broker/server.crt".to_string()
                ),
                (
                    "broker.mqtt.tls.key_file",
                    "/etc/tedge/device-local-certs/tedge-broker/server.key".to_string()
                ),
            ],
            "the CA only matters with require_certificate"
        );
        assert_eq!(plan.copies.len(), 2);
    }

    #[test]
    fn a_listener_requiring_client_certificates_keeps_requiring_them() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.client.port = 8883\n\
             mqtt.client.auth.ca_file = \"/etc/mosquitto/ca_certificates/ca.crt\"\n\
             mqtt.client.auth.cert_file = \"/setup/client.crt\"\n\
             mqtt.client.auth.key_file = \"/setup/client.key\"\n",
        );
        let strict = MosquittoListener {
            require_certificate: true,
            ..tls_listener(8883)
        };
        assert!(matches!(
            check_client_port(&config, std::slice::from_ref(&strict)).unwrap(),
            ClientPort::Import(_)
        ));
        let plan = import_plan(&strict, "/d".into());
        assert!(plan
            .settings
            .contains(&("broker.mqtt.tls.ca_path", "/d/ca.crt".to_string())));
        assert_eq!(plan.copies.len(), 3);
    }

    #[test]
    fn a_port_tedge_broker_serves_from_tedge_toml_needs_nothing() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.client.port = 8883\n\
             mqtt.client.auth.ca_file = \"/etc/tedge/ca.crt\"\n\
             broker.mqtt.tls.bind.port = 8883\n\
             broker.mqtt.tls.cert_file = \"/etc/tedge/server.crt\"\n\
             broker.mqtt.tls.key_file = \"/etc/tedge/server.key\"\n",
        );
        assert_eq!(
            check_client_port(&config, &[tls_listener(8883)]).unwrap(),
            ClientPort::Served
        );
    }

    #[test]
    fn a_port_nobody_would_serve_is_refused() {
        let config = TEdgeConfig::load_toml_str(
            "mqtt.client.port = 8883\n\
             mqtt.client.auth.ca_file = \"/etc/tedge/ca.crt\"\n",
        );
        let err = check_client_port(&config, &[]).unwrap_err().to_string();
        assert!(err.contains("broker.mqtt.tls.bind.port"), "{err}");

        // TLS expected on a port tedge-broker serves without it
        let config =
            TEdgeConfig::load_toml_str("mqtt.client.auth.ca_file = \"/etc/tedge/ca.crt\"\n");
        let err = check_client_port(&config, &[]).unwrap_err().to_string();
        assert!(err.contains("without TLS"), "{err}");

        // A mosquitto listener without TLS for clients that use TLS
        let config = TEdgeConfig::load_toml_str(
            "mqtt.client.port = 8883\n\
             mqtt.client.auth.ca_file = \"/etc/tedge/ca.crt\"\n",
        );
        let err = check_client_port(&config, &[listener(8883)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no certfile and keyfile"), "{err}");
    }

    #[test]
    fn the_copies_are_readable_by_the_owner_only_for_the_key() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        std::fs::write(root.join("s.crt"), "cert").unwrap();
        std::fs::write(root.join("s.key"), "key").unwrap();
        let listener = MosquittoListener {
            certfile: Some(root.join("s.crt")),
            keyfile: Some(root.join("s.key")),
            ..listener(8883)
        };
        let dir = root.join("tedge-broker");
        let plan = import_plan(&listener, &dir);
        copy_listener_files(&plan, &dir, None).unwrap();
        // Again, over the copies of an earlier switch
        copy_listener_files(&plan, &dir, None).unwrap();
        let mode = |name: &str| {
            std::fs::metadata(dir.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("server.key"), 0o600);
        assert_eq!(mode("server.crt"), 0o644);
        assert_eq!(
            std::fs::read_to_string(dir.join("server.key")).unwrap(),
            "key"
        );
    }
}
