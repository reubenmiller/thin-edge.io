//! What mosquitto's configuration restricts and tedge-broker would not
//!
//! tedge-broker does not read mosquitto's configuration. Of its settings, only
//! those of the listeners it takes over ([super::listener]) carry over, so after
//! a switch, clients that mosquitto refuses, or limits to some topics, could do
//! anything. [lost_restrictions] finds these settings, so that the switch is
//! refused instead.

use camino::Utf8Path;
use camino::Utf8PathBuf;
use std::fmt;
use std::net::IpAddr;

/// A line of a mosquitto configuration file
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Line {
    file: Utf8PathBuf,
    /// From 1; 0 for the listener that mosquitto has when none is configured
    number: usize,
    text: String,
}

impl fmt::Display for Line {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.number {
            0 => write!(f, "{}: {}", self.file, self.text),
            n => write!(f, "{}:{n}: {}", self.file, self.text),
        }
    }
}

/// A setting that restricts the clients of mosquitto, but not those of tedge-broker
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Lost {
    pub line: Line,
    pub instead: String,
    /// Already asked for in tedge.toml, so only worth a warning: `tedge connect`
    /// would configure mosquitto the same
    pub asked_for: bool,
}

impl fmt::Display for Lost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "  {}\n    instead: {}", self.line, self.instead)
    }
}

/// A listener that tedge-broker will open
pub(super) struct Served {
    pub port: u16,
    pub address: IpAddr,
    pub interface: Option<String>,
    pub needs_cert: bool,
    pub needs_login: bool,
}

/// Which listeners a setting applies to
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// The one it follows
    Listener,
    /// The one it follows with `per_listener_settings true`, otherwise all
    PerListener,
    All,
}

/// The file that thin-edge.io writes for mosquitto, from tedge.toml
const GENERATED: &str = "mosquitto-conf/tedge-mosquitto.conf";

const USERS: &str = "users with permissions in a configuration file (broker.config_file)";
const CERTIFICATES: &str =
    "client certificates (mqtt.external.ca_path or broker.mqtt.listener.ca_path)";
const NONE: &str = "tedge-broker has no such setting";

/// The settings that tedge-broker never takes over, and what to use instead
const NOT_TAKEN_OVER: [(&str, Reach, &str); 10] = [
    ("acl_file", Reach::PerListener, USERS),
    ("auth_plugin", Reach::PerListener, USERS),
    ("plugin", Reach::PerListener, USERS),
    ("plugin_load", Reach::All, USERS),
    ("global_plugin", Reach::All, USERS),
    ("psk_file", Reach::PerListener, CERTIFICATES),
    ("psk_hint", Reach::Listener, CERTIFICATES),
    ("crlfile", Reach::Listener, NONE),
    ("mount_point", Reach::Listener, NONE),
    ("clientid_prefixes", Reach::All, NONE),
];

/// Plugins of mosquitto that restrict nothing by themselves: the password file is
/// a setting of its own here
const HARMLESS_PLUGINS: [&str; 4] = [
    "password_file",
    "message_logger",
    "persist_sqlite",
    "sparkplug_aware",
];

struct Setting {
    /// The listener it follows: an index in [Mosquitto::listeners]
    listener: Option<usize>,
    reach: Reach,
    key: String,
    value: String,
    line: Line,
}

struct Listener {
    port: u16,
    address: Option<String>,
    line: Line,
}

impl Listener {
    fn ip(&self) -> Option<IpAddr> {
        self.address.as_ref()?.parse().ok()
    }

    /// Whether only clients on the device can connect
    fn is_local(&self) -> bool {
        self.address.as_deref() == Some("localhost") || self.ip().is_some_and(|ip| ip.is_loopback())
    }
}

#[derive(Default)]
struct Mosquitto {
    listeners: Vec<Listener>,
    settings: Vec<Setting>,
    per_listener: bool,
}

impl Mosquitto {
    fn parse(files: &[(Utf8PathBuf, String)]) -> Mosquitto {
        let mut config = Mosquitto::default();
        let mut default_listener = None;
        for (file, text) in files {
            // Each file starts without a listener
            let mut listener = None;
            for (n, text) in text.lines().enumerate() {
                let text = text.trim();
                let mut words = text.split_whitespace();
                let (Some(key), Some(value)) = (words.next(), words.next()) else {
                    continue;
                };
                if key.starts_with('#') {
                    continue;
                }
                let line = Line {
                    file: file.clone(),
                    number: n + 1,
                    text: text.to_string(),
                };
                let reach = match key {
                    // `port` is the listener of the settings that follow no `listener`
                    "listener" | "port" => {
                        let port = value.parse().unwrap_or(0);
                        config.listeners.push(Listener {
                            port,
                            address: words.next().map(str::to_string),
                            line,
                        });
                        let added = Some(config.listeners.len() - 1);
                        match key {
                            "port" => default_listener = added,
                            _ => listener = added,
                        }
                        continue;
                    }
                    "per_listener_settings" => {
                        config.per_listener |= value == "true";
                        continue;
                    }
                    "allow_anonymous" | "password_file" | "plugin_opt_password_file" => {
                        Reach::PerListener
                    }
                    "listener_allow_anonymous" | "require_certificate" | "bind_interface" => {
                        Reach::Listener
                    }
                    _ => match NOT_TAKEN_OVER.iter().find(|(k, _, _)| *k == key) {
                        Some((_, reach, _)) => *reach,
                        None => continue,
                    },
                };
                config.settings.push(Setting {
                    listener,
                    reach,
                    key: key.to_string(),
                    value: value.to_string(),
                    line,
                });
            }
        }
        if let (true, Some((file, _))) = (config.listeners.is_empty(), files.first()) {
            config.listeners.push(Listener {
                port: 1883,
                address: Some("localhost".into()),
                line: Line {
                    file: file.clone(),
                    number: 0,
                    text: "no listener, so only clients on the device".into(),
                },
            });
            default_listener = Some(0);
        }
        for setting in &mut config.settings {
            setting.listener = setting.listener.or(default_listener);
        }
        config
    }

    /// The settings that apply to a listener
    fn settings_of(&self, listener: usize) -> impl DoubleEndedIterator<Item = &Setting> {
        self.settings.iter().filter(move |s| match s.reach {
            Reach::All => true,
            Reach::PerListener if !self.per_listener => true,
            _ => s.listener == Some(listener),
        })
    }

    /// The value of a setting for a listener: the last one given
    fn setting(&self, listener: usize, keys: &[&str]) -> Option<&Setting> {
        self.settings_of(listener)
            .rfind(|s| keys.contains(&s.key.as_str()))
    }

    /// The setting that makes a listener refuse clients without a certificate
    fn needs_cert(&self, listener: usize) -> Option<&Setting> {
        self.setting(listener, &["require_certificate"])
            .filter(|s| s.value == "true")
    }

    /// What makes a listener refuse clients without a password
    fn needs_login(&self, listener: usize) -> Option<&Line> {
        let anonymous = self
            .setting(listener, &["listener_allow_anonymous"])
            .or_else(|| self.setting(listener, &["allow_anonymous"]));
        if anonymous.is_some_and(|s| s.value == "true") {
            return None;
        }
        if let Some(users) = self.setting(listener, &["password_file", "plugin_opt_password_file"])
        {
            return Some(&users.line);
        }
        // Without users, a certificate has to do
        if self.needs_cert(listener).is_some() {
            return None;
        }
        // A configured listener refuses anonymous clients by default
        let own = &self.listeners[listener].line;
        anonymous
            .map(|s| &s.line)
            .or_else(|| (own.number > 0).then_some(own))
    }

    /// The settings of a listener that tedge-broker never takes over
    fn not_taken_over(&self, listener: usize) -> impl Iterator<Item = (&Setting, &'static str)> {
        self.settings_of(listener).filter_map(|s| {
            let (_, _, instead) = NOT_TAKEN_OVER.iter().find(|(key, _, _)| *key == s.key)?;
            let harmless = s.key.contains("plugin")
                && HARMLESS_PLUGINS.iter().any(|p| s.line.text.contains(p));
            (!harmless).then_some((s, *instead))
        })
    }
}

/// The settings of mosquitto that restrict what the clients of the listeners that
/// tedge-broker will open can do, but would not anymore
pub(super) fn lost_restrictions(files: &[(Utf8PathBuf, String)], served: &[Served]) -> Vec<Lost> {
    let mosquitto = Mosquitto::parse(files);
    let mut lost: Vec<Lost> = Vec::new();
    let mut addresses = Vec::new();
    let mut add = |line: &Line, instead: String| {
        if !lost.iter().any(|l| l.line == *line) {
            lost.push(Lost {
                line: line.clone(),
                instead,
                asked_for: false,
            });
        }
    };
    let listeners = || mosquitto.listeners.iter().enumerate();
    for served in served {
        for (n, listener) in listeners().filter(|(_, l)| l.port == served.port) {
            for (setting, instead) in mosquitto.not_taken_over(n) {
                add(&setting.line, instead.to_string());
            }
            if let Some(line) = mosquitto.needs_login(n).filter(|_| !served.needs_login) {
                add(line, format!("{USERS}, or a listener with broker.mqtt.listener.password_file on another port than mqtt.bind.port"));
            }
            if let Some(setting) = mosquitto.needs_cert(n).filter(|_| !served.needs_cert) {
                add(
                    &setting.line,
                    format!("{CERTIFICATES} on another port than mqtt.bind.port"),
                );
            }
            if let Some(setting) = mosquitto.setting(n, &["bind_interface"]) {
                if served.interface.as_ref() != Some(&setting.value) {
                    let instead =
                        "the address of the interface in broker.mqtt.listener.bind.address";
                    add(&setting.line, instead.to_string());
                }
            }
            let only_local = listeners().all(|(_, l)| l.port != served.port || l.is_local());
            if only_local && !served.address.is_loopback() {
                let address = served.address;
                addresses.push(Lost {
                    line: listener.line.clone(),
                    instead: format!("the address 127.0.0.1 in tedge.toml, where it is {address}"),
                    asked_for: listener.line.file.ends_with(GENERATED),
                });
            }
        }
    }
    lost.append(&mut addresses);
    // tedge-broker always has a listener for the clients on the device that asks for
    // nothing, and one for NATS: more than a mosquitto that asks all of them
    let open = |n: usize, l: &Listener| {
        let reachable =
            l.address.is_none() || l.is_local() || l.ip().is_some_and(|ip| ip.is_unspecified());
        reachable
            && mosquitto.needs_login(n).is_none()
            && mosquitto.needs_cert(n).is_none()
            && mosquitto.setting(n, &["bind_interface"]).is_none()
            && mosquitto.not_taken_over(n).next().is_none()
    };
    if !lost.iter().any(|l| !l.asked_for)
        && !mosquitto.listeners.is_empty()
        && !listeners().any(|(n, l)| open(n, l))
    {
        let first = &mosquitto.listeners[0];
        let cert = mosquitto.needs_cert(0).map(|s| &s.line);
        let line = mosquitto.needs_login(0).or(cert).unwrap_or(&first.line);
        lost.push(Lost {
            line: line.clone(),
            asked_for: false,
            instead: format!("{USERS}, as tedge-broker also serves every client on the device, on mqtt.bind.port and broker.nats.bind.port"),
        });
    }
    lost
}

/// The listeners of mosquitto on ports that tedge-broker will not serve
pub(super) fn dropped_listeners(files: &[(Utf8PathBuf, String)], served: &[Served]) -> Vec<Line> {
    Mosquitto::parse(files)
        .listeners
        .into_iter()
        .filter(|l| l.port != 0 && l.line.number > 0 && !served.iter().any(|s| s.port == l.port))
        .map(|l| l.line)
        .collect()
}

/// The main configuration file of mosquitto, the files it includes, and those of
/// the directories thin-edge.io uses. Fails if one cannot be read: it may be the
/// one that restricts access.
pub(super) fn read_files(
    main: &Utf8Path,
    config_dir: &Utf8Path,
) -> anyhow::Result<Vec<(Utf8PathBuf, String)>> {
    use anyhow::Context;
    let read = |file: &Utf8Path| match std::fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("reading {file} (run as root)")),
    };
    let mut files = Vec::new();
    let mut dirs: Vec<Utf8PathBuf> = main
        .parent()
        .map(|dir| dir.join("conf.d"))
        .into_iter()
        .collect();
    dirs.push(config_dir.join("mosquitto-conf"));
    files.extend(read(main)?.map(|text| (main.to_owned(), text)));
    let included = |text: &str| -> Vec<Utf8PathBuf> {
        text.lines()
            .filter_map(|l| l.trim().strip_prefix("include_dir"))
            .map(|dir| dir.trim().into())
            .collect()
    };
    if let Some((_, text)) = files.first() {
        dirs.extend(included(text));
    }
    let mut next = 0;
    while let Some(dir) = dirs.get(next).cloned() {
        next += 1;
        if dirs[..next - 1].contains(&dir) {
            continue;
        }
        let entries = match dir.read_dir_utf8() {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err).with_context(|| format!("reading {dir} (run as root)")),
        };
        let mut paths: Vec<_> = entries
            .flatten()
            .map(|e| e.path().to_owned())
            .filter(|p| p.extension() == Some("conf"))
            .collect();
        paths.sort();
        for path in paths {
            if let Some(text) = read(&path)? {
                dirs.extend(included(&text));
                files.push((path, text));
            }
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    fn on(port: u16, address: &str) -> Served {
        Served {
            port,
            address: address.parse().unwrap(),
            interface: None,
            needs_cert: false,
            needs_login: false,
        }
    }

    /// The numbers of the lines of mosquitto's configuration that are lost
    fn lost(text: &str, served: &[Served]) -> Vec<usize> {
        let files = [("m.conf".into(), text.to_string())];
        lost_restrictions(&files, served)
            .iter()
            .map(|lost| lost.line.number)
            .collect()
    }

    const OPEN: &str = "listener 1883 127.0.0.1\nallow_anonymous true\n";

    #[test_case("", &[]; "anonymous clients on the device")]
    #[test_case("acl_file /a", &[3]; "acl")]
    #[test_case("plugin /usr/lib/mosquitto_dynamic_security.so", &[3]; "plugin")]
    #[test_case("global_plugin /usr/lib/mosquitto_message_logger.so", &[]; "message logger")]
    #[test_case("clientid_prefixes tedge", &[3]; "client ids")]
    #[test_case("bind_interface eth0", &[3]; "interface")]
    #[test_case("password_file /p", &[]; "a password that is not required")]
    #[test_case("password_file /p\nallow_anonymous false", &[3]; "password")]
    #[test_case("allow_anonymous false", &[3]; "nobody")]
    #[test_case("require_certificate true", &[3]; "certificate")]
    #[test_case("# acl_file /a", &[]; "comment")]
    fn a_restriction_of_the_clients_port_is_lost(more: &str, expected: &[usize]) {
        let text = format!("{OPEN}{more}\n");
        assert_eq!(lost(&text, &[on(1883, "127.0.0.1")]), expected);
    }

    #[test]
    fn a_port_that_was_only_for_the_device_stays_so() {
        assert_eq!(lost(OPEN, &[on(1883, "0.0.0.0")]), [1]);
        // The address in a file of thin-edge.io is the one of tedge.toml some time ago
        let generated = [(
            "/etc/tedge/mosquitto-conf/tedge-mosquitto.conf".into(),
            OPEN.to_string(),
        )];
        let address = lost_restrictions(&generated, &[on(1883, "0.0.0.0")]);
        assert!(address.len() == 1 && address[0].asked_for);
        // mosquitto without a listener
        assert_eq!(lost("persistence true", &[on(1883, "0.0.0.0")]), [0]);
        assert!(lost("persistence true", &[on(1883, "127.0.0.1")]).is_empty());
        assert_eq!(
            lost(
                "allow_anonymous false\npassword_file /p",
                &[on(1883, "127.0.0.1")]
            ),
            [2]
        );
        // No mosquitto
        assert!(lost_restrictions(&[], &[on(1883, "0.0.0.0")]).is_empty());
    }

    /// As with mosquitto 2.1: see also `per_listener_settings` in mosquitto.conf(5)
    #[test]
    fn a_setting_applies_to_every_listener_unless_set_per_listener() {
        let text = "listener 8883\nallow_anonymous false\npassword_file /p\nacl_file /a\n\
                    listener 1883 127.0.0.1\nallow_anonymous true\n";
        let served = [on(1883, "127.0.0.1")];
        assert_eq!(lost(text, &served), [4]);
        let text = format!("per_listener_settings true\n{text}");
        assert!(lost(&text, &served).is_empty());
    }

    #[test]
    fn restrictions_that_carry_over_are_not_lost() {
        let text = "per_listener_settings true\nlistener 1883 127.0.0.1\nallow_anonymous true\n\
                    listener 8883\nallow_anonymous false\npassword_file /p\nrequire_certificate true\n";
        let served = |needs_cert, needs_login| {
            let external = Served {
                needs_cert,
                needs_login,
                ..on(8883, "0.0.0.0")
            };
            lost(text, &[on(1883, "127.0.0.1"), external])
        };
        assert!(served(true, true).is_empty());
        assert_eq!(served(true, false), [6]);
        assert_eq!(served(false, true), [7]);
    }

    /// tedge-broker always has a port for clients on the device without a password
    #[test]
    fn a_mosquitto_that_restricts_every_client_is_not_replaced() {
        let text = "listener 8883\nallow_anonymous false\npassword_file /p\n";
        let tls = Served {
            needs_login: true,
            ..on(8883, "0.0.0.0")
        };
        assert_eq!(lost(text, &[on(1883, "127.0.0.1"), tls]), [3]);
    }

    #[test]
    fn the_configuration_that_thin_edge_generates_restricts_nothing_more() {
        let main = "per_listener_settings true\nlistener 1883 127.0.0.1\nallow_anonymous true\n\
                    require_certificate false\nlistener 8883 0.0.0.0\nallow_anonymous false\n\
                    require_certificate true\nuse_identity_as_username true\nbind_interface eth0\n\
                    cafile /ca\ncertfile /c\nkeyfile /k\n";
        let external = Served {
            needs_cert: true,
            interface: Some("eth0".into()),
            ..on(8883, "0.0.0.0")
        };
        assert!(lost(main, &[on(1883, "127.0.0.1"), external]).is_empty());
    }

    #[test]
    fn listeners_that_are_not_served_are_reported() {
        let files = [(
            Utf8PathBuf::from("m.conf"),
            format!("{OPEN}listener 9001\nprotocol websockets\n"),
        )];
        let dropped = dropped_listeners(&files, &[on(1883, "127.0.0.1")]);
        let dropped: Vec<_> = dropped.iter().map(ToString::to_string).collect();
        assert_eq!(dropped, ["m.conf:3: listener 9001"]);
    }

    #[test]
    fn included_directories_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let dir = Utf8Path::from_path(dir.path()).unwrap();
        for d in ["tedge/mosquitto-conf", "conf.d", "more"] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
        }
        let main = dir.join("mosquitto.conf");
        std::fs::write(&main, format!("include_dir {dir}/more\n")).unwrap();
        for file in [
            "tedge/mosquitto-conf/a.conf",
            "conf.d/b.conf",
            "more/c.conf",
        ] {
            std::fs::write(dir.join(file), OPEN).unwrap();
        }
        std::fs::write(dir.join("more/README"), OPEN).unwrap();
        let files = read_files(&main, &dir.join("tedge")).unwrap();
        assert_eq!(files.len(), 4);
        // One that cannot be read may be the one that restricts access
        std::fs::write(dir.join("more/d.conf"), [0xff]).unwrap();
        read_files(&main, &dir.join("tedge")).unwrap_err();
    }
}
