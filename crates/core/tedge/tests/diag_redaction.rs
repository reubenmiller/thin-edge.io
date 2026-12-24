//! The diag plugin of tedge-broker must not copy secrets into its archive

use std::io::Write;
use std::process::Command;
use std::process::Stdio;

const PLUGIN: &str =
    include_str!("../../../../configuration/contrib/diag-plugins/09_tedge_broker.sh");

/// Runs a function of the plugin on `input`
fn run(function: &str, input: &str) -> String {
    let start = PLUGIN.find(&format!("{function}() {{")).unwrap();
    let end = start + PLUGIN[start..].find("\n}\n").unwrap() + 3;
    let script = format!("{}{function}", &PLUGIN[start..end]);
    let mut sh = Command::new("sh")
        .args(["-eu", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    sh.stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    String::from_utf8(sh.wait_with_output().unwrap().stdout).unwrap()
}

#[test]
fn secrets_of_a_configuration_file_are_redacted() {
    // Every form that docs/src/operate/tedge-broker shows or nats-server accepts
    let secret = r#"
password: SECRET
  "password" = "SECRET, with \"quotes\" SECRET"
PASSWORD SECRET
authorization { user: a, password: SECRET }
users: [ {user: tedge, password: "SECRET", permissions: {publish: "te.>"}}, {user: b, pass: 'SECRET'} ]
{ password: SECRET, user: x }
token: "SECRET"
{ nkey: SECRET }
url: "nats://user:SECRET/SECRET@hub:7422"
urls: [ "tls://SECRET@a", "tls://b:SECRET@c" ]
operator: eyJSECRET.eyJSECRET
resolver_preload: { ACCOUNT: eyJSECRET.SECRET }
hash: "$2a$11$SECRET"
"#;
    let redacted = run("redact_conf", secret);
    assert!(!redacted.contains("SECRET"), "{redacted}");
    // What helps to debug stays
    for kept in [
        "user: tedge",
        "permissions: {publish: \"te.>\"}",
        "@hub:7422",
        "user: b",
        "ACCOUNT:",
    ] {
        assert!(redacted.contains(kept), "{kept} in {redacted}");
    }

    let plain = "listen: 127.0.0.1:4222\nmqtt { listen: 127.0.0.1:1883 }\nmax_payload: 1MB\n\
                 jetstream { store_dir: \"/var/tedge/broker\" }\nno_auth_user: a\n";
    assert_eq!(run("redact_conf", plain), plain);
}

#[test]
fn secrets_of_the_settings_are_redacted() {
    let settings = "broker.leaf.url=nats://user:SECRET/SECRET@hub:7422\n\
                    broker.leaf.token=SECRET\nmqtt.bind.port=1883\n";
    let redacted = run("redact", settings);
    assert!(!redacted.contains("SECRET"), "{redacted}");
    assert!(redacted.contains("@hub:7422\n"), "{redacted}");
    assert!(redacted.contains("mqtt.bind.port=1883\n"), "{redacted}");
}
