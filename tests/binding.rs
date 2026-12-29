use hdb_config::{Config, Cursor, Errors, yaml};
use std::path::Path;

#[test]
fn legacy_dummy_and_console_defaults() {
    let plan = homedatabroker::load(Path::new("tests/fixtures/dummy-console.yaml")).unwrap();
    let source = &plan.sources[0];
    assert_eq!(source.id, "dummy");
    let homedatabroker::Source::Dummy(dummy) = &source.config else {
        panic!("expected dummy")
    };
    assert_eq!(dummy.cron, "*/2 * * * * *");
    assert_eq!(dummy.metrics.len(), 3);
    let metric = &dummy.metrics[2];
    assert_eq!(metric.id, "dummy3");
    assert_eq!(metric.unit, None);
    assert_eq!((metric.min_value, metric.max_value), (0.0, 10000.0));
    let homedatabroker::Output::Console(console) = &plan.outputs[0].config else {
        panic!("expected console")
    };
    assert_eq!(console.metrics[1].source, "dummy.dummy3");
}

#[derive(Config)]
struct Example {
    #[config(rename = "deviceID")]
    device: String,
    #[config(default = -1.0)]
    upper_limit: f64,
    #[config(default = true)]
    use_tls: bool,
}

#[test]
fn explicit_values_override_defaults_and_external_names_are_exact() {
    let tree = yaml::parse("deviceID: 001\nupperLimit: 0\nuseTls: false").unwrap();
    let at = Cursor {
        file: Path::new("test.yaml"),
        path: "example".into(),
        node: &tree,
    };
    let mut errors = Errors::default();
    let config = Example::decode(at, &mut errors);
    let config = errors.finish(config).unwrap().unwrap();
    assert_eq!(config.device, "001");
    assert_eq!(config.upper_limit, 0.0);
    assert!(!config.use_tls);
}
