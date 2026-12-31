use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{env, fs, process};

const BROKER: &str = env!("CARGO_BIN_EXE_homedatabroker");

fn validate(root: &str, includes: &[(&str, &str)], expected: i32) -> String {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let index = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!("hdb-validate-{}-{index}", process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("root.yaml"), root).unwrap();
    for (name, yaml) in includes {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, yaml).unwrap();
    }
    let output = Command::new(BROKER)
        .current_dir(&dir)
        .args(["validate", "--config", "root.yaml"])
        .output()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    assert_eq!(output.status.code(), Some(expected), "{root}\n{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stdout.contains("secret-token") && !stderr.contains("secret-token"));
    if expected == 0 {
        assert!(stderr.is_empty(), "{stderr}");
        stdout.trim_end().to_owned()
    } else {
        assert!(stdout.is_empty(), "{stdout}");
        assert!(!stderr.is_empty(), "{root}");
        stderr
    }
}

#[test]
fn diagnostics_never_expand_aliased_secrets_or_print_malformed_keys() {
    // A literal identifier would be printable. Only alias provenance suppresses it.
    let preamble = "sources: [{type: other, id: x, enabled: false, password: &pw SECRET123}]\n";
    for suffix in [
        "*pw : 1",
        "outputs: [{type: console, id: x, metrics: [{source: a, *pw : xyz}]}]",
        "outputs: [{type: console, id: x, metrics: [{source: a}], password:secret-token}]",
        "\"bad\\nforged\": 1",
    ] {
        let errors = validate(&format!("{preamble}{suffix}"), &[], 1);
        assert!(!errors.contains("SECRET123"));
        assert_eq!(errors.lines().count(), 1, "{errors}");
    }
}

#[test]
fn bad_utf8_counts_towards_the_total_input_budget() {
    let dir = env::temp_dir().join(format!("hdb-budget-{}", process::id()));
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("root.yaml"),
        format!("includes:\n{}", "  - bad.yaml\n".repeat(10)),
    )
    .unwrap();
    fs::write(dir.join("bad.yaml"), vec![0xff; 1024 * 1024]).unwrap();
    let output = Command::new(BROKER)
        .current_dir(&dir)
        .args(["validate", "--config", "root.yaml"])
        .output()
        .unwrap();
    fs::remove_dir_all(dir).unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(errors.matches("cannot read UTF-8").count(), 7);
    assert_eq!(errors.matches("size limit").count(), 3);
}

#[test]
fn only_source_ids_reserve_the_dot() {
    let input = "sources:\n  - id: roof\n    type: dummy\n    cron: '*/5 * * * * *'\n    metrics: [{id: east.power}]\noutputs: [{id: out.debug, type: console, metrics: [{source: roof.east.power}]}]";
    validate(input, &[], 0);
    let invalid = input.replace("id: roof", "id: roof.east");
    let errors = validate("includes: [solar.yaml]", &[("solar.yaml", &invalid)], 1);
    assert!(
        errors.contains("solar.yaml:2:9: sources[0].id:"),
        "{errors}"
    );
    validate(
        "sources: [{id: roof.east, type: future, enabled: false}]",
        &[],
        1,
    );
}

#[test]
fn usage_is_not_a_configuration_error() {
    for args in [
        vec!["validate"],
        vec!["validate", "--config"],
        vec!["validate", "--other", "secret-token"],
    ] {
        let output = Command::new(BROKER).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(!output.stderr.is_empty());
    }
}

#[test]
fn counts_only_active_components_in_separate_namespaces() {
    let yaml = "sources:
  - type: dummy
    id: shared
    cron: '0 */5 * * * *'
    metrics:
      - {id: first, minValue: -2.5, maxValue: 0, unit: °C}
      - {id: second}
sources:
  - {type: other, id: shared, enabled: false, password: secret-token}
outputs:
  - {type: console, id: shared, enabled: true, metrics: [{source: unregistered}]}
outputs:
  - {type: console, id: off, enabled: false, metrics: []}
  - {type: console, id: second, metrics: [{source: another}]}";
    assert_eq!(
        validate(yaml, &[], 0),
        "Valid configuration: 1 sources, 2 outputs"
    );
}

#[test]
fn reports_each_independent_error_once_at_its_external_location() {
    let errors = validate(
        "includes: [sub/list.yaml]",
        &[
            ("sub/list.yaml", "includes: [bad.yaml]"),
            (
                "sub/bad.yaml",
                "sources:
  - type: dummy
    id: a
    cron: '0 * * * * *'
    metrics:
      - {}
      - id: b
        minValue: secret-token
        maxValue: 1e9999
        extra: secret-token
outputs:
  - type: console
    id: out
    metrics:
      - source: ''",
            ),
        ],
        1,
    );
    let expected = [
        "bad.yaml:6:9: sources[0].metrics[0].id:",
        "bad.yaml:8:19: sources[0].metrics[1].minValue:",
        "bad.yaml:9:19: sources[0].metrics[1].maxValue:",
        "bad.yaml:10:9: sources[0].metrics[1].extra:",
        "bad.yaml:15:17: outputs[0].metrics[0].source:",
    ];
    assert_eq!(errors.lines().count(), expected.len(), "{errors}");
    for location in expected {
        assert!(errors.contains(location), "missing {location} in {errors}");
    }
}

#[test]
fn includes_are_inserted_in_place_before_duplicate_id_checks() {
    let output = "outputs: [{type: console, id: x, metrics: [{source: y}]}]";
    let root = format!("includes: [first.yaml, second.yaml]\n{output}");
    let errors = validate(&root, &[("first.yaml", output), ("second.yaml", output)], 1);
    assert_eq!(errors.lines().count(), 2, "{errors}");
    for file in ["second.yaml:1:", "root.yaml:2:"] {
        assert!(
            errors
                .lines()
                .any(|line| line.contains(file) && line.contains(".id:")),
            "{errors}"
        );
    }
}

#[test]
fn only_active_include_paths_are_cycles() {
    let root = "includes: [child.yaml, child.yaml]";
    assert_eq!(
        validate(root, &[("child.yaml", "{}")], 0),
        "Valid configuration: 0 sources, 0 outputs"
    );
    let errors = validate(
        "includes: [child.yaml]",
        &[("child.yaml", "includes: [./root.yaml]")],
        1,
    );
    assert!(errors.contains("child.yaml:1:12:"), "{errors}");
}

#[test]
fn disabled_entries_still_need_scalar_headers_and_strict_activation() {
    for entry in [
        "{enabled: false, id: a}",
        "{enabled: false, type: other, id: []}",
        "{enabled: false, type: {}, id: a}",
        "{type: console, id: a, enabled: FALSE, metrics: [{source: b}]}",
        "{type: other, id: a}",
    ] {
        validate(&format!("outputs: [{entry}]"), &[], 1);
    }
}

#[test]
fn modbus_checks_address_span_and_fields_without_connecting() {
    let source = "sources:\n- type: modbus-tcp\n  id: grid\n  connection: {host: example.invalid, port: 502}\n  unitId: 255\n  cron: '14/15 * * * * *'\n  metrics:\n    - {id: energy, type: input, format: uint32, register: 65534, scale: -1024}";
    for kind in ["modbus-tcp", "modbus-udp"] {
        validate(&source.replace("modbus-tcp", kind), &[], 0);
    }
    let errors = validate(
        &source
            .replace("65534", "65535")
            .replace("input", "holding")
            .replace("-1024", "1025")
            .replace("255", "256")
            .replace("502", "0")
            .replace("14/15", "60/15"),
        &[],
        1,
    );
    for field in [
        "connection.port",
        "unitId",
        "cron",
        "metrics[0].register",
        "metrics[0].type",
        "metrics[0].scale",
    ] {
        assert!(errors.contains(&format!("sources[0].{field}:")), "{errors}");
    }
    for (before, after) in [
        ("uint32", "float32"),
        ("65534", "-1"),
        ("502", "65536"),
        ("example.invalid", "secret-token invalid"),
        ("255", "-1"),
        ("-1024", "-1025"),
    ] {
        validate(&source.replace(before, after), &[], 1);
    }
}

#[test]
fn sums_validate_graph_and_mark_invalid_input_locations() {
    let source = "sources:\n- id: a\n  type: aggregation\n  cron: '*/5 * * * * *'\n  metrics:\n    - {id: total, aggregation: sum, inputMetrics: [b.power], expireInputsAfter: 30s}\n- id: b\n  type: aggregation\n  cron: '14/15 * * * * *'\n  metrics:\n    - {id: power, aggregation: sum, inputMetrics: [raw.power], requireAllInputs: true}";
    validate(source, &[], 0);
    let too_long = source.replace("- id: a", &format!("- id: {}", "z".repeat(257)));
    let errors = validate(&too_long, &[], 1);
    assert!(
        errors.contains("sources[0].id: aggregation source ID exceeds"),
        "{errors}"
    );
    for input in ["a.total", "b.power"] {
        let graph = source.replace("raw.power", input);
        let errors = validate("includes: [graph.yaml]", &[("graph.yaml", &graph)], 1);
        assert!(
            errors.contains("graph.yaml:") && errors.contains("dependency cycle"),
            "{errors}"
        );
    }
    let duplicate = format!("{source}\n    - {{id: power, aggregation: sum, inputMetrics: [x.y]}}");
    assert!(validate(&duplicate, &[], 1).contains("duplicate aggregation result"));
    for (before, after, field) in [
        ("30s", "-1s", "expireInputsAfter"),
        ("30s", "secret-token", "expireInputsAfter"),
        ("*/5", "*/0", "cron"),
        ("sum,", "avg,", "aggregation"),
        ("[b.power]", "[]", "inputMetrics"),
        ("b.power", "secret-token", "inputMetrics[0]"),
    ] {
        let errors = validate(&source.replace(before, after), &[], 1);
        assert!(errors.contains(&format!(".{field}:")), "{errors}");
    }
}

#[test]
fn sum_plan_has_bounded_results_and_dependencies() {
    let spec = |nodes: usize, terms: usize| {
        let refs = vec!["in.x"; terms].join(", ");
        let mut text = String::from(
            "sources:\n- id: a\n  type: aggregation\n  cron: '* * * * * *'\n  metrics:\n",
        );
        for i in 0..nodes {
            text.push_str(&format!(
                "    - {{id: m{i}, aggregation: sum, inputMetrics: [{refs}]}}\n"
            ));
        }
        text
    };
    validate(&spec(256, 16), &[], 0);
    for (nodes, terms) in [(257, 1), (17, 256), (1, 257)] {
        validate(&spec(nodes, terms), &[], 1);
    }
}

#[test]
fn rejects_invalid_structure_and_present_but_empty_values() {
    for yaml in [
        "[]",
        "{}\n---\n{}",
        "unknown: secret-token",
        "sources: [secret-token",
        "outputs: [{type: console, id: a, id: b, metrics: [{source: c}]}]",
        "outputs: [{type: console, id: '', metrics: [{source: c}]}]",
        "outputs: [{type: console, id: a, metrics: []}]",
        "sources: [{type: dummy, id: a, cron: '', metrics: [{id: b}]}]",
        "sources: [{type: dummy, id: a, cron: '0 * * * * *', metrics: []}]",
    ] {
        validate(yaml, &[], 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn serial_sml_validates_without_opening_a_device() {
    let source = "sources:\n- id: meter\n  type: sml-serial\n  connection: {port: /missing/secret-token, baud: 9600}";
    validate(source, &[], 0);
    validate(&source.replace(", baud: 9600", ""), &[], 0);
    for (before, after, field) in [
        ("9600", "0", "baud"),
        ("9600", "4000001", "baud"),
        ("/missing/secret-token", "secret-token", "port"),
    ] {
        let errors = validate(&source.replace(before, after), &[], 1);
        assert!(
            errors.contains(&format!(".connection.{field}:")),
            "{errors}"
        );
    }
    let duplicate = format!(
        "{source}\n- id: second\n  type: sml-serial\n  connection: {{port: /missing/secret-token, baud: 19200}}"
    );
    assert!(validate(&duplicate, &[], 1).contains("duplicate serial port"));
}
