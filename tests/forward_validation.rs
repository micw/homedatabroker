//! Offline CLI checks only. The synthetic observer's mounted keys need not exist.
use std::{
    env, fs,
    io::Write,
    process::{self, Command},
    sync::atomic::{AtomicUsize, Ordering},
};

const MESH: &str = include_str!("fixtures/meshcore.yaml");

fn validate(yaml: &str, expected: i32) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = env::temp_dir().join(format!("hdb-forward-{}-{n}.yaml", process::id()));
    fs::File::create_new(&path)
        .unwrap()
        .write_all(yaml.as_bytes())
        .unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_homedatabroker"))
        .args(["validate", "--config"])
        .arg(&path)
        .output()
        .unwrap();
    fs::remove_file(path).unwrap();
    let stdout = String::from_utf8(result.stdout).unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    for value in ["secret-token", "D75A9801", "/keys/"] {
        assert!(!stdout.contains(value) && !stderr.contains(value));
    }
    assert_eq!(result.status.code(), Some(expected), "{stderr}");
    if expected == 0 {
        assert!(stderr.is_empty());
    } else {
        assert!(stdout.is_empty());
    }
    stderr
}

fn reject(yaml: &str, why: &str) {
    let errors = validate(yaml, 1);
    assert_eq!(errors.lines().count(), 1, "{errors}");
    assert!(errors.contains(why), "expected {why}: {errors}");
}

#[test]
fn invalid_fields_do_not_mask_siblings_or_repeat_diagnostics() {
    let yaml = "outputs:
  - id: broken
    type: mqtt
    mqttHost: observer.example.invalid
    mqttPort: 0
    mqttClientId: []
    mqttTransport: websocket
    mqttTls: true
    mqttPath: /?secret-token
    authentication:
      type: secret-token
      publicKey: []
      privateKeyFile: secret-token
      publicKeyFile: secret-token
      extra: secret-token
    maxInFlight: []
    extra: secret-token
    lastWill: {topic: '+', qos: 2, retain: false, payload: {}}
    forward:
      - {source: '', topic: '+', delivery: secret-token, retain: [], qos: 0, extra: secret-token}
      - {source: observer.status, topic: out, delivery: state, expireAfter: 0s, onExpire: secret-token, qos: 2, retain: false, extra: secret-token}
";
    let errors = validate(yaml, 1);
    let paths = [
        "mqttPort",
        "mqttClientId",
        "mqttPath",
        "authentication.type",
        "authentication.publicKey",
        "authentication.privateKeyFile",
        "authentication.publicKeyFile",
        "authentication.extra",
        "maxInFlight",
        "extra",
        "lastWill.topic",
        "lastWill.qos",
        "lastWill.retain",
        "lastWill.payload",
        "forward[0].source",
        "forward[0].topic",
        "forward[0].delivery",
        "forward[0].retain",
        "forward[0].qos",
        "forward[0].extra",
        "forward[1].expireAfter",
        "forward[1].onExpire",
        "forward[1].qos",
        "forward[1].retain",
        "forward[1].extra",
    ];
    assert_eq!(errors.lines().count(), paths.len(), "{errors}");
    for path in paths {
        assert!(
            errors.contains(&format!(": outputs[0].{path}: ")),
            "missing {path}: {errors}"
        );
    }
    assert!(errors.contains(":9:15: outputs[0].mqttPath:"));
    assert!(errors.contains(":14:22: outputs[0].authentication.publicKeyFile:"));
    assert!(errors.contains(":15:7: outputs[0].authentication.extra: unknown field"));
    assert!(!errors.contains("maxAge"));
}

#[test]
fn meshcore_requires_verified_transport_and_mounted_identity() {
    validate(MESH, 0);
    for (from, to, why) in [
        ("mqttTls: true", "mqttTls: false", ".mqttTls:"),
        ("mqttPort: 443", "mqttPort: 65536", ".mqttPort:"),
        (
            "mqttTransport: websocket",
            "mqttTransport: []",
            ".mqttTransport:",
        ),
        ("mqttPath: /", "mqttPath: //secret-token", ".mqttPath:"),
        ("mqttPath: /", "mqttPath: /../secret-token", ".mqttPath:"),
        ("mqttPath: /", "mqttPath: /?secret-token", ".mqttPath:"),
        ("mqttPath: /", "mqttPath: []", ".mqttPath:"),
        ("observer.example.invalid", "127.0.0.1", ".mqttHost:"),
        (
            "/keys/public-key",
            "secret-token",
            ".authentication.publicKeyFile:",
        ),
        (
            "/keys/private-key",
            "secret-token",
            ".authentication.privateKeyFile:",
        ),
        (
            "publicKey: D75",
            "publicKey: d75",
            ".authentication.publicKey:",
        ),
        (
            "mqttPath: /",
            "mqttUsername: secret-token\n    mqttPassword: secret-token",
            "static credentials",
        ),
        ("delivery: state", "delivery: []", ".forward[1].delivery:"),
        (
            "expireAfter: 150s",
            "expireAfter: 0s",
            ".forward[1].expireAfter:",
        ),
        ("maxInFlight: 32", "maxInFlight: 33", ".maxInFlight:"),
    ] {
        reject(&MESH.replace(from, to), why);
    }
}

#[test]
fn meshcore_binds_region_offline_identity_and_message_sources() {
    for (from, to, why) in [
        ("meshcore/LEJ/", "meshcore/ABC/", "matching lastWill topic"),
        ("origin_id: D75", "origin_id: F75", "offline identity"),
        ("publicKey: D75", "publicKey: F75", "matching observer"),
        ("originId: D75", "originId: F75", "matching observer"),
        (
            "topics: [meshcore/D75",
            "topics: [meshcore/F75",
            "matching observer",
        ),
        ("meshcorePacket", "meshcoreStatus", "matching observer"),
        ("observer.packets", "observer.status", "matching observer"),
        (
            "observer.status",
            "observer.missing",
            "existing source.message",
        ),
    ] {
        reject(&MESH.replacen(from, to, 1), why);
    }
    // Change the event's region alone; status and Will still agree.
    let mixed = MESH.replace(
        "observer.packets\n        topic: meshcore/LEJ/",
        "observer.packets\n        topic: meshcore/ABC/",
    );
    reject(&mixed, "matching region");
    reject(
        &MESH.replace("meshcore/LEJ/", "meshcore/Lej/"),
        "matching observer",
    );
}

const SIMPLE: &str = "sources:
  - id: local
    type: mqtt
    mqttHost: local.invalid
    subscribe:
      - {topics: [input], extract: MESSAGE, message: raw}
      - {topics: [temperature], metric: temperature}
  - id: display
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - {id: temp, aggregation: last, inputMetrics: [local.temperature], expireInputsAfter: 30s}
outputs:
  - id: uplink
    type: mqtt
    mqttHost: target.invalid
    mqttClientId: uplink
    lastWill: {topic: offline, qos: 1, retain: true, payload: {status: offline}}
    forward:
      - {source: local.raw, topic: events, qos: 1, retain: false, delivery: event}
";

#[test]
fn forward_is_exclusive_and_owns_both_event_and_will_topics() {
    validate(SIMPLE, 0);
    reject(
        &SIMPLE.replace("local.raw", "local.temperature"),
        "existing source.message",
    );
    reject(
        &SIMPLE.replace("topic: events", "topic: offline"),
        "duplicate MQTT output topic",
    );
    for field in ["metrics", "messages"] {
        reject(
            &format!("{SIMPLE}    {field}: []\n"),
            &format!(".{field}: unknown field"),
        );
    }
    let other = format!("{SIMPLE}  - id: other\n    type: mqtt\n    mqttHost: TARGET.invalid\n");
    reject(
        &format!(
            "{other}    mqttClientId: uplink
    forward: [{{source: local.raw, topic: other, qos: 1, retain: false, delivery: event}}]
"
        ),
        "duplicate MQTT forwarding client ID",
    );
    for topic in ["events", "offline"] {
        reject(
            &format!("{other}    metrics: [{{source: local.temperature, topic: {topic}}}]\n"),
            "duplicate MQTT output topic",
        );
        reject(
            &format!(
                "{other}    qos: 1
    retain: true
    publishOnChange: true
    availability: {{topic: ready}}
    messages:
      - topic: {topic}
        format: JSON
        fields: {{temperature: {{source: display.temp, required: true}}}}
"
            ),
            "duplicate MQTT output topic",
        );
    }
}
