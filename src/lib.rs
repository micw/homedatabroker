//! HomeDataBroker domain types and offline configuration.

pub mod aggregation;
pub mod ecowitt;
pub mod http;
pub mod measurement;
pub mod modbus;
pub mod mqtt;
pub mod routing;
pub mod runtime;
#[cfg(target_os = "linux")]
pub mod serial;
mod sml;
mod value;

/// Apache StringUtils.isBlank uses Java Character.isWhitespace, not Unicode White_Space.
fn java_blank(text: &str) -> bool {
    text.chars().all(|c| matches!(c, '\t'..='\r' | '\u{001c}'..=' ' | '\u{1680}' | '\u{2000}'..='\u{2006}' | '\u{2008}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{205f}' | '\u{3000}'))
}

#[test]
fn java_blank_distinguishes_control_and_nonbreaking_spaces() {
    assert!(java_blank("\u{1c}\t\u{2003}"));
    assert!(!java_blank("\u{a0}"));
    assert!(!java_blank("\u{2007}"));
    assert!(!java_blank("\u{202f}"));
}

use hdb_config::{
    Config, Cursor, Diagnostic, Errors, Record,
    yaml::{self, Kind},
};
use std::{
    collections::HashSet,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Plan {
    pub sources: Vec<Component<Source>>,
    pub outputs: Vec<Component<Output>>,
}

impl Plan {
    /// Compile existing console references separately from structural validation.
    /// A well-formed reference may name a source that is not active yet.
    pub fn router(&self) -> Result<routing::Router, String> {
        let mut router = routing::Router::default();
        for (i, output) in self.outputs.iter().enumerate() {
            match &output.config {
                Output::Console(console) => {
                    for (j, metric) in console.metrics.iter().enumerate() {
                        let rule = routing::Rule::new(&metric.source)
                            .map_err(|why| format!("outputs[{i}].metrics[{j}].source: {why}"))?;
                        router.add(&output.id, rule);
                    }
                }
                Output::Forward(_) => {} // Raw messages never enter numeric routing.
                Output::State(_) => {}   // Composed from a whole aggregation tick.
                Output::Mqtt(publisher) => {
                    for rule in &publisher.routes {
                        router.add(&output.id, rule.clone());
                    }
                }
                Output::OpenMetrics(http) => {
                    for rule in &http.metrics {
                        router.add(&output.id, rule.clone());
                    }
                }
            }
        }
        Ok(router)
    }
}

pub enum Output {
    Mqtt(mqtt::Publisher),
    State(Box<mqtt::state::Publisher>),
    Forward(Box<mqtt::forward::Target>),
    Console(Console),
    OpenMetrics(Box<http::OpenMetrics>),
}

pub enum Source {
    Aggregation(aggregation::Aggregation),
    Dummy(Dummy),
    Ecowitt(ecowitt::Ecowitt),
    Mqtt(mqtt::Mqtt),
    Modbus(modbus::Modbus),
    #[cfg(target_os = "linux")]
    Serial(serial::Serial),
}

pub struct Component<T> {
    pub id: String,
    pub config: T,
}

#[derive(Config)]
pub struct Dummy {
    #[config(non_empty)]
    pub cron: String,
    #[config(non_empty)]
    pub metrics: Vec<DummyMetric>,
}

#[derive(Config)]
pub struct DummyMetric {
    #[config(non_empty)]
    pub id: String,
    pub unit: Option<String>,
    #[config(default = 0.0)]
    pub min_value: f64,
    #[config(default = 10000.0)]
    pub max_value: f64,
}

#[derive(Config)]
pub struct Console {
    #[config(non_empty)]
    pub metrics: Vec<ConsoleMetric>,
}

#[derive(Config)]
pub struct ConsoleMetric {
    #[config(non_empty)]
    pub source: String,
}

const MIB: u64 = 1024 * 1024;

#[derive(Default)]
struct Loader {
    active: Vec<PathBuf>,
    files: usize,
    bytes: u64,
    ids: HashSet<(String, String)>,
    push_routes: HashSet<(std::net::SocketAddr, String)>,
    output_sites: Vec<Vec<Diagnostic>>,
    plan: Plan,
    errors: Errors,
}

/// Validates the whole graph before making any component available to a caller.
pub fn load(file: &Path) -> Result<Plan, Vec<Diagnostic>> {
    let mut loader = Loader::default();
    loader.visit(file, None);
    let plan = loader.errors.finish(loader.plan)?;
    aggregation::Program::compile(&plan).map_err(|why| vec![why])?;
    ecowitt::validate_routes(&plan, &loader.output_sites).map_err(|why| vec![why])?;
    mqtt::state::validate(&plan).map_err(|why| vec![why])?;
    mqtt::forward::validate(&plan).map_err(|why| vec![why])?;
    Ok(plan)
}

impl Loader {
    fn visit(&mut self, file: &Path, origin: Option<Cursor<'_>>) {
        let error = |errors: &mut Errors, message| match &origin {
            Some(site) => site.error(errors, message),
            None => errors.push(Diagnostic {
                file: file.into(),
                line: 1,
                column: 1,
                path: "root".into(),
                message,
            }),
        };
        self.files += 1;
        if self.files > 64 || self.active.len() >= 16 {
            return error(&mut self.errors, "include limit exceeded");
        }
        let Ok(real) = file.canonicalize() else {
            return error(&mut self.errors, "cannot resolve file");
        };
        if self.active.contains(&real) {
            return error(&mut self.errors, "include cycle");
        }
        if !real.is_file() {
            return error(&mut self.errors, "expected a regular file");
        }
        let remaining = (8 * MIB).saturating_sub(self.bytes).min(MIB);
        if remaining == 0 {
            return error(&mut self.errors, "configuration size limit exceeded");
        }
        // Charge partial reads and malformed UTF-8 too. One extra byte detects overflow.
        let mut data = Vec::new();
        let read = File::open(&real).and_then(|f| f.take(remaining + 1).read_to_end(&mut data));
        self.bytes += data.len() as u64;
        if data.len() as u64 > remaining {
            return error(&mut self.errors, "configuration size limit exceeded");
        }
        let (Ok(_), Ok(text)) = (read, std::str::from_utf8(&data)) else {
            return error(&mut self.errors, "cannot read UTF-8 configuration");
        };
        let root = match yaml::parse(text) {
            Ok(node) => node,
            Err(e) => {
                return self.errors.push(Diagnostic {
                    file: file.into(),
                    line: e.line,
                    column: e.column,
                    path: "root".into(),
                    message: e.message,
                });
            }
        };
        self.active.push(real);
        self.sections(Cursor {
            file,
            path: "root".into(),
            node: &root,
        });
        self.active.pop();
    }

    fn sections(&mut self, root: Cursor<'_>) {
        let Kind::Mapping(entries) = &root.node.kind else {
            return root.error(&mut self.errors, "expected a mapping");
        };
        // Unlike object fields, top-level keys may repeat. Process each in place.
        for (k, v) in entries {
            let Kind::Scalar(section) = &k.kind else {
                root.child(k, "root".into())
                    .error(&mut self.errors, "expected a section name");
                continue;
            };
            if !matches!(section.as_str(), "includes" | "sources" | "outputs") {
                root.child(k, k.diagnostic_key().into())
                    .error(&mut self.errors, "unknown section");
                continue;
            }
            let group = root.child(v, section.clone());
            let Some(items) = group.items(&mut self.errors) else {
                continue;
            };
            for (i, item) in items.iter().enumerate() {
                let c = group.child(item, format!("{section}[{i}]"));
                if section == "includes" {
                    if let Some(path) = c.scalar(&mut self.errors) {
                        self.visit(&root.file.with_file_name(path), Some(c));
                    }
                } else {
                    self.component(section, c);
                }
            }
        }
    }

    fn component(&mut self, section: &str, c: Cursor<'_>) {
        let errors = &mut self.errors;
        let Some(mut fields) = c.fields(errors) else {
            return;
        };
        let id_at = fields.location("id");
        let type_at = fields.location("type");
        let kind = fields.read::<String>("type", errors);
        let id = fields.read::<String>("id", errors);
        if section == "sources" && id.as_ref().is_some_and(|id| id.contains('.')) {
            id_at.error(errors, "source id must not contain '.'");
        }
        if fields.read_or("enabled", errors, || true) != Some(true) {
            return;
        }
        if let Some(id) = &id {
            if id.is_empty() {
                id_at.error(errors, "must not be empty");
            } else if !self.ids.insert((section.into(), id.clone())) {
                id_at.error(errors, "duplicate component id");
            }
        }
        let state = kind.as_deref() == Some("mqtt") && fields.contains("messages");
        let forward = kind.as_deref() == Some("mqtt") && fields.contains("forward");
        if section == "outputs" {
            let at = fields.location(if forward {
                "forward"
            } else if state {
                "messages"
            } else {
                "metrics"
            });
            if let Kind::Sequence(items) = &at.node.kind {
                self.output_sites.push(
                    items
                        .iter()
                        .enumerate()
                        .map(|(index, item)| Diagnostic {
                            file: at.file.into(),
                            line: item.line,
                            column: item.column,
                            path: format!("{}[{index}]", at.path),
                            message: "invalid output mapping",
                        })
                        .collect(),
                );
            }
        }
        match (section, kind.as_deref()) {
            ("sources", Some("ecowitt")) => {
                let path = fields.location("path");
                if let (Some(id), Some(config)) =
                    (id, ecowitt::Ecowitt::decode_fields(fields, errors))
                {
                    if !self
                        .push_routes
                        .insert((config.listen, config.path.clone()))
                    {
                        path.error(errors, "duplicate HTTP push route");
                    }
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Ecowitt(config),
                    });
                }
            }
            ("sources", Some("aggregation")) => {
                if id.as_ref().is_some_and(|s| s.len() > 256) {
                    id_at.error(errors, "aggregation source ID exceeds 256 bytes");
                }
                if let (Some(id), Some(config)) =
                    (id, aggregation::Aggregation::decode_fields(fields, errors))
                {
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Aggregation(config),
                    });
                }
            }
            ("sources", Some("dummy")) => {
                if let (Some(id), Some(config)) = (id, Dummy::decode_fields(fields, errors)) {
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Dummy(config),
                    });
                }
            }
            ("sources", Some(transport @ ("modbus-tcp" | "modbus-udp"))) => {
                if let (Some(id), Some(config)) =
                    (id, modbus::Modbus::decode(transport, fields, errors))
                {
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Modbus(config),
                    });
                }
            }
            #[cfg(target_os = "linux")]
            ("sources", Some("sml-serial")) => {
                let at = fields.location("connection");
                if let (Some(id), Some(config)) =
                    (id, serial::Serial::decode_fields(fields, errors))
                {
                    let duplicate = self.plan.sources.iter().any(|source| {
                        matches!(&source.config, Source::Serial(other) if other.port() == config.port())
                    });
                    if duplicate {
                        at.error(errors, "duplicate serial port");
                    }
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Serial(config),
                    });
                }
            }
            ("sources", Some("mqtt")) => {
                if let (Some(id), Some(config)) = (id, mqtt::Mqtt::decode_fields(fields, errors)) {
                    if let Err(why) = config.validate() {
                        type_at.error(errors, why);
                    }
                    self.plan.sources.push(Component {
                        id,
                        config: Source::Mqtt(config),
                    });
                }
            }
            ("outputs", Some("mqtt")) if forward => {
                if let (Some(id), Some(config)) =
                    (id, mqtt::forward::Target::decode_fields(fields, errors))
                {
                    self.plan.outputs.push(Component {
                        id,
                        config: Output::Forward(Box::new(config)),
                    });
                }
            }
            ("outputs", Some("mqtt")) if state => {
                if let (Some(id), Some(config)) =
                    (id, mqtt::state::Publisher::decode_fields(fields, errors))
                {
                    self.plan.outputs.push(Component {
                        id,
                        config: Output::State(Box::new(config)),
                    });
                }
            }
            ("outputs", Some("mqtt")) => {
                if let (Some(id), Some(config)) =
                    (id, mqtt::Publisher::decode_fields(fields, errors))
                {
                    self.plan.outputs.push(Component {
                        id,
                        config: Output::Mqtt(config),
                    });
                }
            }
            ("outputs", Some("console")) => {
                if let (Some(id), Some(config)) = (id, Console::decode_fields(fields, errors)) {
                    self.plan.outputs.push(Component {
                        id,
                        config: Output::Console(config),
                    });
                }
            }
            ("outputs", Some("openmetrics")) => {
                if let (Some(id), Some(config)) =
                    (id, http::OpenMetrics::decode_fields(fields, errors))
                {
                    self.plan.outputs.push(Component {
                        id,
                        config: Output::OpenMetrics(Box::new(config)),
                    });
                }
            }
            (_, Some(_)) => type_at.error(errors, "unsupported component type"),
            (_, None) => {}
        }
    }
}
