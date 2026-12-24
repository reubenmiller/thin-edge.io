//! Whether tedge-broker will serve the port that thin-edge.io's MQTT clients
//! connect to, and taking over mosquitto's listener for them when it would not.
//!
//! thin-edge.io's MQTT clients connect to `mqtt.client.port`, over TLS when
//! `mqtt.client.auth.ca_file` or `ca_dir` is set, and with a user name and
//! password when `mqtt.client.auth.username` is set. With mosquitto, the
//! listener for them is often a `listener` block added to mosquitto's own
//! configuration (see the MQTT TLS configuration guide), which tedge-broker does
//! not read: it serves such a listener from `broker.mqtt.listener.*` in
//! tedge.toml. Without this check, a switch would leave every client unable to
//! connect.

use super::access::Served;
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
    /// `password_file`, or `plugin_opt_password_file` of the password file plugin
    pub password_file: Option<Utf8PathBuf>,
}

impl MosquittoListener {
    fn tls(&self) -> bool {
        self.certfile.is_some() && self.keyfile.is_some()
    }
}

/// The `listener` blocks of a mosquitto configuration file. Settings after a
/// `listener` line belong to it, up to the next one; a password file named
/// before the first listener applies to every listener without one.
pub(super) fn parse_mosquitto_listeners(file: &Utf8Path, text: &str) -> Vec<MosquittoListener> {
    let mut listeners: Vec<MosquittoListener> = Vec::new();
    let mut global_password_file = None;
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
                    password_file: None,
                });
            }
            continue;
        }
        let Some(value) = value else { continue };
        let is_password_file = matches!(key, "password_file" | "plugin_opt_password_file");
        let Some(listener) = listeners.last_mut() else {
            if is_password_file {
                global_password_file = Some(Utf8PathBuf::from(value));
            }
            continue;
        };
        match key {
            "certfile" => listener.certfile = Some(value.into()),
            "keyfile" => listener.keyfile = Some(value.into()),
            "cafile" => listener.cafile = Some(value.into()),
            "capath" => listener.capath = Some(value.into()),
            "require_certificate" => listener.require_certificate = value == "true",
            _ if is_password_file => listener.password_file = Some(value.into()),
            _ => {}
        }
    }
    for listener in &mut listeners {
        if listener.password_file.is_none() {
            listener.password_file.clone_from(&global_password_file);
        }
    }
    listeners
}

/// The listeners in the files of [super::access::read_files]
pub(super) fn mosquitto_listeners(files: &[(Utf8PathBuf, String)]) -> Vec<MosquittoListener> {
    files
        .iter()
        .flat_map(|(file, text)| parse_mosquitto_listeners(file, text))
        .collect()
}

/// What tedge-broker needs so that thin-edge.io's clients can connect to it
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClientPort {
    /// tedge-broker serves the port as the clients expect
    Served,
    /// tedge-broker would serve it from `broker.mqtt.listener.*` set to this
    /// listener of mosquitto (or set again, as mosquitto's has changed)
    Import(MosquittoListener),
}

/// How the clients connect
struct Client {
    port: u16,
    tls: bool,
    has_cert: bool,
    has_login: bool,
}

impl Client {
    fn of(config: &TEdgeConfig) -> Self {
        let auth = config.mqtt_client_auth_config();
        Client {
            port: config.mqtt.client.port.get(),
            tls: auth.ca_file.is_some() || auth.ca_dir.is_some(),
            has_cert: auth.client_cert.is_some(),
            has_login: auth.username.is_some(),
        }
    }

    fn how(&self) -> &'static str {
        if self.tls {
            "over TLS"
        } else {
            "without TLS"
        }
    }

    /// Whether the clients can connect to a listener, or why not
    fn check(
        &self,
        what: &str,
        tls: bool,
        needs_cert: bool,
        needs_login: bool,
    ) -> anyhow::Result<()> {
        let port = self.port;
        if tls != self.tls {
            bail!(
                "thin-edge.io's MQTT clients connect to port {port} (mqtt.client.port) {}, but {what} \
                serves that port {}",
                self.how(),
                if tls { "over TLS" } else { "without TLS" },
            );
        }
        if needs_cert && !self.has_cert {
            bail!(
                "{what} requires a client certificate on port {port}, but thin-edge.io's MQTT clients \
                have none: set mqtt.client.auth.cert_file and mqtt.client.auth.key_file"
            );
        }
        if needs_login && !self.has_login {
            bail!(
                "{what} requires a user name and password on port {port}, but thin-edge.io's MQTT clients \
                have none: set mqtt.client.auth.username and mqtt.client.auth.password_file"
            );
        }
        Ok(())
    }
}

/// The settings of `broker.mqtt.listener.*`, by key; `None` for a key not set
pub(super) type ListenerSettings = Vec<(&'static str, Option<String>)>;

pub(super) const LISTENER_KEYS: [&str; 6] = [
    "broker.mqtt.listener.bind.port",
    "broker.mqtt.listener.bind.address",
    "broker.mqtt.listener.cert_file",
    "broker.mqtt.listener.key_file",
    "broker.mqtt.listener.ca_path",
    "broker.mqtt.listener.password_file",
];

/// The current settings of `broker.mqtt.listener.*`
pub(super) fn current_listener(config: &TEdgeConfig) -> ListenerSettings {
    let l = &config.broker.mqtt.listener;
    let path = |p: Option<&tedge_config::models::AbsolutePath>| p.map(|p| p.to_string());
    let values = [
        l.bind.port.or_none().map(|p| p.to_string()),
        // The address only counts with a port
        l.bind.port.or_none().map(|_| l.bind.address.to_string()),
        path(l.cert_file.or_none()),
        path(l.key_file.or_none()),
        path(l.ca_path.or_none()),
        path(l.password_file.or_none()),
    ];
    LISTENER_KEYS.into_iter().zip(values).collect()
}

/// Whether tedge-broker, configured by tedge.toml, serves the port the clients
/// connect to (`mqtt.client.port`), in the way they connect (TLS or not, with a
/// client certificate or not, with a password or not). If not, or if
/// `broker.mqtt.listener.*` was imported (its files are in `managed_dir`, or it
/// is not set) and mosquitto's listener on that port has changed since, the
/// listener of mosquitto to take over; or why neither works.
pub(super) fn check_client_port(
    config: &TEdgeConfig,
    mosquitto: &[MosquittoListener],
    managed_dir: &Utf8Path,
) -> anyhow::Result<ClientPort> {
    let client = Client::of(config);
    let port = client.port;

    if port == config.mqtt.bind.port.get() {
        client.check("tedge-broker (mqtt.bind.*)", false, false, false)?;
        return Ok(ClientPort::Served);
    }
    let external = &config.mqtt.external;
    if external.bind.port.or_none() == Some(&port) {
        let tls = external.cert_file.or_none().is_some() && external.key_file.or_none().is_some();
        let needs_cert = tls && external.ca_path.or_none().is_some();
        client.check("tedge-broker (mqtt.external.*)", tls, needs_cert, false)?;
        return Ok(ClientPort::Served);
    }

    let current = current_listener(config);
    let listener = &config.broker.mqtt.listener;
    let configured = listener.bind.port.or_none().map(|p| p.get()) == Some(port);
    // Imported earlier, so mosquitto's settings are the ones to follow
    let managed = [
        listener.cert_file.or_none(),
        listener.key_file.or_none(),
        listener.password_file.or_none(),
    ]
    .into_iter()
    .flatten()
    .all(|p| Utf8Path::new(p.as_str()).starts_with(managed_dir));

    let to_set = "Set broker.mqtt.listener.bind.port (and broker.mqtt.listener.cert_file and key_file for TLS, \
        ca_path to require client certificates, password_file to require a password), \
        or mqtt.client.port to mqtt.bind.port";
    let mosquitto = mosquitto.iter().find(|l| l.port == port);
    match (configured, mosquitto) {
        (true, Some(mosquitto)) if managed => {
            check_mosquitto_listener(&client, mosquitto)?;
            let plan = import_plan(mosquitto, managed_dir);
            if plan.settings == current && plan.copies_are_current() {
                Ok(ClientPort::Served)
            } else {
                Ok(ClientPort::Import(mosquitto.clone()))
            }
        }
        (true, _) => {
            let tls =
                listener.cert_file.or_none().is_some() && listener.key_file.or_none().is_some();
            client.check(
                "tedge-broker (broker.mqtt.listener.*)",
                tls,
                listener.ca_path.or_none().is_some(),
                listener.password_file.or_none().is_some(),
            )?;
            Ok(ClientPort::Served)
        }
        (false, Some(mosquitto)) => {
            check_mosquitto_listener(&client, mosquitto)?;
            if listener.bind.port.or_none().is_some() && !managed {
                bail!(
                    "taking over mosquitto's listener on port {port} for thin-edge.io's MQTT clients would \
                    replace the listener that broker.mqtt.listener.* sets up on port {}. {to_set}",
                    listener.bind.port.or_none().map_or(0, |p| p.get())
                );
            }
            Ok(ClientPort::Import(mosquitto.clone()))
        }
        (false, None) => bail!(
            "thin-edge.io's MQTT clients connect to port {port} (mqtt.client.port) {}, which \
            tedge-broker would not serve. {to_set}",
            client.how()
        ),
    }
}

/// Whether tedge-broker can serve a listener of mosquitto as the clients use it
fn check_mosquitto_listener(client: &Client, listener: &MosquittoListener) -> anyhow::Result<()> {
    let port = listener.port;
    let what = format!("mosquitto's listener in {}", listener.file);
    if client.tls && !listener.tls() {
        bail!(
            "thin-edge.io's MQTT clients connect to port {port} over TLS, but {what} has no certfile \
            and keyfile"
        );
    }
    if listener.require_certificate && listener.cafile.is_none() && listener.capath.is_none() {
        bail!("{what} on port {port} requires client certificates but names no cafile or capath");
    }
    client.check(
        &what,
        listener.tls(),
        listener.require_certificate,
        listener.password_file.is_some(),
    )?;
    if let Some(address) = &listener.address {
        if address.parse::<IpAddr>().is_err() {
            bail!(
                "{what} on port {port} binds to {address}, which is not an IP address: \
                set broker.mqtt.listener.* instead"
            );
        }
    }
    Ok(())
}

/// The tedge.toml settings that make tedge-broker serve a mosquitto listener,
/// with its files copied to `dir`
pub(super) struct ImportedListener {
    pub settings: ListenerSettings,
    pub copies: Vec<(Utf8PathBuf, Utf8PathBuf)>,
}

impl ImportedListener {
    /// Whether the copies have the contents of mosquitto's files
    fn copies_are_current(&self) -> bool {
        self.copies.iter().all(
            |(from, to)| match (std::fs::read(from), std::fs::read(to)) {
                (Ok(a), Ok(b)) => a == b,
                _ => false,
            },
        )
    }
}

pub(super) fn import_plan(listener: &MosquittoListener, dir: &Utf8Path) -> ImportedListener {
    let address = listener
        .address
        .as_deref()
        .and_then(|a| a.parse::<IpAddr>().ok())
        // mosquitto listens on all interfaces without an address
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
    let mut copies = Vec::new();
    // Copies, which tedge-broker can read as the user of system.toml: mosquitto's are
    // usually readable by mosquitto only, and must stay so for a switch back.
    let mut copy = |from: &Option<Utf8PathBuf>, name: &str| {
        from.as_ref().map(|from| {
            let to = dir.join(name);
            copies.push((from.clone(), to.clone()));
            to.to_string()
        })
    };
    let (cert_file, key_file) = match listener.tls() {
        true => (
            copy(&listener.certfile, "server.crt"),
            copy(&listener.keyfile, "server.key"),
        ),
        false => (None, None),
    };
    let ca_path = match (
        listener.require_certificate,
        &listener.cafile,
        &listener.capath,
    ) {
        (true, Some(_), _) => copy(&listener.cafile, "ca.crt"),
        // A directory of CA certificates, which are not secret
        (true, None, Some(capath)) => Some(capath.to_string()),
        _ => None,
    };
    let password_file = copy(&listener.password_file, "passwords");
    let values = [
        Some(listener.port.to_string()),
        Some(address.to_string()),
        cert_file,
        key_file,
        ca_path,
        password_file,
    ];
    ImportedListener {
        settings: LISTENER_KEYS.into_iter().zip(values).collect(),
        copies,
    }
}

/// The listeners that tedge-broker opens with tedge.toml, with the settings
/// `listener` of `broker.mqtt.listener.*`
pub(super) fn served(config: &TEdgeConfig, listener: &ListenerSettings) -> Vec<Served> {
    const ANY: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut served = vec![Served {
        port: config.mqtt.bind.port.get(),
        address: config.mqtt.bind.address,
        interface: None,
        needs_cert: false,
        needs_login: false,
    }];
    let external = &config.mqtt.external;
    if let Some(port) = external.bind.port.or_none() {
        served.push(Served {
            port: *port,
            address: external.bind.address.or_none().copied().unwrap_or(ANY),
            interface: external.bind.interface.or_none().cloned(),
            needs_cert: external.ca_path.or_none().is_some(),
            needs_login: false,
        });
    }
    let value = |key: &str| {
        let (_, value) = listener.iter().find(|(k, _)| k.ends_with(key))?;
        value.as_deref()
    };
    if let Some(port) = value("bind.port").and_then(|p| p.parse().ok()) {
        served.push(Served {
            port,
            address: value("bind.address")
                .and_then(|a| a.parse().ok())
                .unwrap_or(ANY),
            interface: None,
            needs_cert: value("ca_path").is_some(),
            needs_login: value("password_file").is_some(),
        });
    }
    served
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
        let is_key = matches!(to.file_name(), Some("server.key" | "passwords"));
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

    const MANAGED: &str = "/etc/tedge/device-local-certs/tedge-broker";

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
            password_file: None,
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

    fn check(toml: &str, mosquitto: &[MosquittoListener]) -> anyhow::Result<ClientPort> {
        check_client_port(
            &TEdgeConfig::load_toml_str(toml),
            mosquitto,
            Utf8Path::new(MANAGED),
        )
    }

    fn setting(plan: &ImportedListener, key: &str) -> Option<String> {
        plan.settings
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.clone())
    }

    const TLS_CLIENTS: &str = "mqtt.client.port = 8883\n\
        mqtt.client.auth.ca_file = \"/etc/mosquitto/ca_certificates/ca.crt\"\n";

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
listener_allow_anonymous false
plugin /usr/lib/mosquitto/libmosquitto_password_file.so
plugin_opt_password_file /etc/mosquitto/pwfile
";
        let file = Utf8Path::new("/etc/mosquitto/conf.d/secure-listener.conf");
        assert_eq!(
            parse_mosquitto_listeners(file, text),
            vec![
                tls_listener(8883),
                MosquittoListener {
                    address: Some("127.0.0.1".into()),
                    password_file: Some("/etc/mosquitto/pwfile".into()),
                    ..listener(1884)
                }
            ]
        );
    }

    #[test]
    fn a_password_file_before_the_listeners_is_theirs() {
        let text = "password_file /etc/mosquitto/pwfile\nlistener 1884\nlistener 1885\n";
        let listeners = parse_mosquitto_listeners(Utf8Path::new("/m.conf"), text);
        assert!(listeners
            .iter()
            .all(|l| l.password_file == Some("/etc/mosquitto/pwfile".into())));
    }

    #[test]
    fn the_default_setup_needs_nothing() {
        assert_eq!(check("", &[]).unwrap(), ClientPort::Served);
    }

    #[test]
    fn a_tls_listener_of_mosquitto_is_taken_over() {
        let found = check(TLS_CLIENTS, &[listener(1884), tls_listener(8883)]).unwrap();
        assert_eq!(found, ClientPort::Import(tls_listener(8883)));

        let plan = import_plan(&tls_listener(8883), MANAGED.into());
        assert_eq!(
            plan.settings,
            vec![
                ("broker.mqtt.listener.bind.port", Some("8883".into())),
                ("broker.mqtt.listener.bind.address", Some("0.0.0.0".into())),
                (
                    "broker.mqtt.listener.cert_file",
                    Some(format!("{MANAGED}/server.crt"))
                ),
                (
                    "broker.mqtt.listener.key_file",
                    Some(format!("{MANAGED}/server.key"))
                ),
                ("broker.mqtt.listener.ca_path", None),
                ("broker.mqtt.listener.password_file", None),
            ],
            "the CA only matters with require_certificate"
        );
        assert_eq!(plan.copies.len(), 2);
    }

    #[test]
    fn a_listener_requiring_client_certificates_keeps_requiring_them() {
        let toml = format!(
            "{TLS_CLIENTS}mqtt.client.auth.cert_file = \"/setup/client.crt\"\n\
             mqtt.client.auth.key_file = \"/setup/client.key\"\n"
        );
        let strict = MosquittoListener {
            require_certificate: true,
            ..tls_listener(8883)
        };
        assert!(matches!(
            check(&toml, std::slice::from_ref(&strict)).unwrap(),
            ClientPort::Import(_)
        ));
        let plan = import_plan(&strict, "/d".into());
        assert_eq!(
            setting(&plan, "broker.mqtt.listener.ca_path"),
            Some("/d/ca.crt".into())
        );
        assert_eq!(plan.copies.len(), 3);

        // Clients without a certificate could not connect
        let err = check(TLS_CLIENTS, &[strict]).unwrap_err().to_string();
        assert!(err.contains("mqtt.client.auth.cert_file"), "{err}");
    }

    #[test]
    fn a_listener_with_a_password_file_is_taken_over_for_clients_with_a_login() {
        let with_passwords = MosquittoListener {
            password_file: Some("/etc/mosquitto/pwfile".into()),
            ..listener(1884)
        };
        let toml = "mqtt.client.port = 1884\n\
            mqtt.client.auth.username = \"testuser\"\n\
            mqtt.client.auth.password_file = \"/etc/tedge/.password\"\n";
        assert!(matches!(
            check(toml, std::slice::from_ref(&with_passwords)).unwrap(),
            ClientPort::Import(_)
        ));
        let plan = import_plan(&with_passwords, MANAGED.into());
        assert_eq!(
            setting(&plan, "broker.mqtt.listener.password_file"),
            Some(format!("{MANAGED}/passwords"))
        );
        assert_eq!(setting(&plan, "broker.mqtt.listener.cert_file"), None);

        let err = check("mqtt.client.port = 1884\n", &[with_passwords])
            .unwrap_err()
            .to_string();
        assert!(err.contains("mqtt.client.auth.username"), "{err}");
    }

    #[test]
    fn a_listener_set_up_by_hand_is_kept() {
        let toml = format!(
            "{TLS_CLIENTS}broker.mqtt.listener.bind.port = 8883\n\
             broker.mqtt.listener.cert_file = \"/etc/tedge/server.crt\"\n\
             broker.mqtt.listener.key_file = \"/etc/tedge/server.key\"\n"
        );
        assert_eq!(
            check(&toml, &[tls_listener(8883)]).unwrap(),
            ClientPort::Served
        );

        // Nor replaced by mosquitto's listener on another port
        let toml = "mqtt.client.port = 1884\n\
            broker.mqtt.listener.bind.port = 8883\n\
            broker.mqtt.listener.cert_file = \"/etc/tedge/server.crt\"\n\
            broker.mqtt.listener.key_file = \"/etc/tedge/server.key\"\n";
        let err = check(toml, &[listener(1884)]).unwrap_err().to_string();
        assert!(err.contains("would replace"), "{err}");
    }

    #[test]
    fn an_imported_listener_follows_mosquitto() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        let managed = root.join("tedge-broker");
        std::fs::write(root.join("s.crt"), "cert").unwrap();
        std::fs::write(root.join("s.key"), "key").unwrap();
        let mosquitto = MosquittoListener {
            certfile: Some(root.join("s.crt")),
            keyfile: Some(root.join("s.key")),
            ..listener(8883)
        };
        let plan = import_plan(&mosquitto, &managed);
        copy_listener_files(&plan, &managed, None).unwrap();
        let mut toml = TLS_CLIENTS.to_string();
        for (key, value) in &plan.settings {
            if let Some(value) = value {
                toml.push_str(&format!("{key} = \"{value}\"\n"));
            }
        }
        let toml = toml.replace("bind.port = \"8883\"", "bind.port = 8883");
        let check = |mosquitto: &MosquittoListener| {
            check_client_port(
                &TEdgeConfig::load_toml_str(&toml),
                std::slice::from_ref(mosquitto),
                &managed,
            )
            .unwrap()
        };

        assert_eq!(check(&mosquitto), ClientPort::Served, "nothing changed");

        std::fs::write(root.join("s.crt"), "renewed").unwrap();
        assert!(
            matches!(check(&mosquitto), ClientPort::Import(_)),
            "a renewed certificate"
        );
        std::fs::write(root.join("s.crt"), "cert").unwrap();

        let with_passwords = MosquittoListener {
            password_file: Some(root.join("pw")),
            ..mosquitto.clone()
        };
        let toml_login = format!("{toml}mqtt.client.auth.username = \"u\"\n");
        let changed = check_client_port(
            &TEdgeConfig::load_toml_str(&toml_login),
            &[with_passwords],
            &managed,
        )
        .unwrap();
        assert!(matches!(changed, ClientPort::Import(_)), "a password file");
    }

    #[test]
    fn a_port_nobody_would_serve_is_refused() {
        let err = check(TLS_CLIENTS, &[]).unwrap_err().to_string();
        assert!(err.contains("broker.mqtt.listener.bind.port"), "{err}");

        // TLS expected on a port tedge-broker serves without it
        let err = check("mqtt.client.auth.ca_file = \"/etc/tedge/ca.crt\"\n", &[])
            .unwrap_err()
            .to_string();
        assert!(err.contains("without TLS"), "{err}");

        // A mosquitto listener without TLS for clients that use TLS
        let err = check(TLS_CLIENTS, &[listener(8883)])
            .unwrap_err()
            .to_string();
        assert!(err.contains("no certfile and keyfile"), "{err}");
    }

    #[test]
    fn the_copies_are_readable_by_the_owner_only_for_secrets() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = Utf8Path::from_path(tmp.path()).unwrap();
        std::fs::write(root.join("s.crt"), "cert").unwrap();
        std::fs::write(root.join("s.key"), "key").unwrap();
        std::fs::write(root.join("pw"), "u:hash").unwrap();
        let listener = MosquittoListener {
            certfile: Some(root.join("s.crt")),
            keyfile: Some(root.join("s.key")),
            password_file: Some(root.join("pw")),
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
        assert_eq!(mode("passwords"), 0o600);
        assert_eq!(mode("server.crt"), 0o644);
        assert_eq!(
            std::fs::read_to_string(dir.join("server.key")).unwrap(),
            "key"
        );
    }
}
