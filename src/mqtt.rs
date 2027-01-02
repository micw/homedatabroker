//! MQTT 3.1.1 measurements, retained state and directed messages. One PUBLISH is one acquisition, even when
//! several subscription mappings match. Remote state never gates readiness.
mod connection;
pub(crate) mod forward;
pub(crate) mod forward_transport;
mod json;
pub(crate) mod latest;
mod mesh_auth;
mod message;
mod publish;
pub(crate) mod state;
mod state_fields;
mod state_transport;
pub use publish::Publisher;
mod mapping;
use crate::sml;
#[cfg(test)]
pub(crate) mod tests;

pub use connection::run;
pub(crate) use connection::run_observed;

use hdb_config::{Config, Cursor, Errors, Fields, Record};
use mapping::{LabelTemplates, Template, ValueMap};
use rumqttc::{QoS, SubscribeFilter, tokio_rustls::rustls::pki_types::ServerName};

const MAX_TOPIC: usize = 1024;
const MAX_FIELD: usize = 256;
const MAX_PACKET: usize = sml::MAX_PACKET;

pub struct Mqtt {
    broker: Broker,
    subscribe: Vec<Subscription>,
}

impl Config for Mqtt {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Self::decode_fields(c.fields(errors)?, errors)
    }
}

impl Record for Mqtt {
    fn decode_fields(mut f: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let broker = Broker::read(&mut f, errors);
        let subscribe = f.non_empty("subscribe", errors);
        f.finish(errors);
        Some(Self {
            broker: broker?,
            subscribe: subscribe?,
        })
    }
}

struct Broker {
    mqtt_host: String,
    mqtt_port: Option<Port>,
    mqtt_tls: bool,
    mqtt_username: Option<String>,
    mqtt_password: Option<String>,
}

impl Broker {
    // Normalize endpoint spellings offline. Do not resolve DNS during validation.
    fn endpoint(&self) -> (String, u16) {
        let host = self.mqtt_host.trim_end_matches('.');
        let canonical = match host.parse::<std::net::IpAddr>() {
            Ok(ip) => ip.to_canonical().to_string(),
            Err(_) => host.to_ascii_lowercase(),
        };
        (canonical, self.port())
    }

    fn validate(&self) -> Result<(), &'static str> {
        ServerName::try_from(self.mqtt_host.as_str()).map_err(|_| "invalid mqttHost")?;
        if self
            .mqtt_username
            .as_ref()
            .is_some_and(|s| s.contains('\0') || s.len() > 4096)
            || self.mqtt_password.as_ref().is_some_and(|s| s.len() > 4096)
        {
            return Err("invalid MQTT credentials or credential longer than 4096 bytes");
        }
        Ok(())
    }
    fn read(f: &mut Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let host = f.non_empty("mqttHost", errors);
        let port = f.read("mqttPort", errors);
        let tls = f.read_or("mqttTls", errors, || false);
        let user = f.read("mqttUsername", errors);
        let password = f.read("mqttPassword", errors);
        Some(Self {
            mqtt_host: host?,
            mqtt_port: port?,
            mqtt_tls: tls?,
            mqtt_username: user?,
            mqtt_password: password?,
        })
    }

    fn port(&self) -> u16 {
        self.mqtt_port
            .as_ref()
            .map_or(if self.mqtt_tls { 8883 } else { 1883 }, |p| p.0)
    }
}

struct Subscription {
    topics: Vec<Filter>,
    qos: Level,
    retained: Retained,
    extract: Extract,
    metrics: Vec<mapping::Metric>,
    message: Option<message::Mapping>,
}

#[derive(Config)]
struct SubscriptionConfig {
    #[config(non_empty)]
    topics: Vec<Filter>,
    #[config(default = Level(QoS::ExactlyOnce))]
    qos: Level,
    #[config(default = Retained::Ignore)]
    retained: Retained,
    #[config(default = Extract::Raw)]
    extract: Extract,
    time: Option<json::TimeField>,
    metric: Option<Template>,
    value: Option<Template>,
    value_map: Option<ValueMap>,
    unit: Option<Template>,
    #[config(default = LabelTemplates::default())]
    labels: LabelTemplates,
}

#[derive(Config)]
struct MetricConfig {
    name: Template,
    #[config(default = Template::value())]
    value: Template,
    value_map: Option<ValueMap>,
    time: Option<json::TimeField>,
    unit: Option<Template>,
    #[config(default = LabelTemplates::default())]
    labels: LabelTemplates,
}

// Keep marks only while binding; the runtime plan does not borrow the YAML tree.
struct Locations<'a> {
    name: Cursor<'a>,
    value: Cursor<'a>,
    value_map: Cursor<'a>,
    labels: Cursor<'a>,
    unit: Cursor<'a>,
    time: Cursor<'a>,
}

impl<'a> Locations<'a> {
    fn new(fields: &Fields<'a>, name: &str) -> Self {
        Self {
            name: fields.location(name),
            value: fields.location("value"),
            value_map: fields.location("valueMap"),
            labels: fields.location("labels"),
            unit: fields.location("unit"),
            time: fields.location("time"),
        }
    }
}

impl Config for Subscription {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut fields = c.fields(errors)?;
        // Use a disjoint schema so neither side accepts fields from the other.
        if let hdb_config::yaml::Kind::Scalar(kind) = &fields.location("extract").node.kind
            && kind == "MESSAGE"
        {
            fields.take("extract");
            return message::decode(fields, errors);
        }
        let common = Locations::new(&fields, "metric");
        let list = fields.location("metrics");
        let entries = fields.take("metrics");
        let cfg = SubscriptionConfig::decode_fields(fields, errors);
        let mut metrics = Vec::new();
        if let Some(cfg) = &cfg {
            cfg.check_defaults(&common, errors);
        }
        if let Some(entries) = entries {
            let items = entries.items(errors)?;
            if !(1..=256).contains(&items.len()) {
                list.error(errors, "expected 1 to 256 metric mappings");
                return None;
            }
            for (index, item) in items.iter().enumerate() {
                let at = entries.child(item, format!("{}[{index}]", entries.path));
                let Some(fields) = at.fields(errors) else {
                    continue;
                };
                let location = Locations::new(&fields, "name");
                let Some(entry) = MetricConfig::decode_fields(fields, errors) else {
                    continue;
                };
                if let Some(cfg) = &cfg {
                    metrics.push(mapping::Metric::bind(entry, cfg, &location, errors));
                }
            }
            let cfg = cfg.as_ref()?;
            if cfg.metric.is_some() {
                list.error(errors, "provide exactly one of metric or metrics");
            }
            if cfg.value.is_some() {
                common
                    .value
                    .error(errors, "put value on each metrics entry");
            }
            if cfg.value_map.is_some() {
                common
                    .value_map
                    .error(errors, "put valueMap on each metrics entry");
            }
            if metrics.len() != items.len() {
                return None;
            }
        } else if let Some(cfg) = &cfg {
            let Some(name) = cfg.metric.clone() else {
                list.error(errors, "provide exactly one of metric or metrics");
                return None;
            };
            let entry = MetricConfig {
                name,
                value: cfg.value.clone().unwrap_or_else(Template::value),
                value_map: cfg.value_map.clone(),
                unit: None,
                time: None,
                labels: LabelTemplates::default(),
            };
            metrics.push(mapping::Metric::bind(entry, cfg, &common, errors));
        }
        let cfg = cfg?;
        Some(Self {
            topics: cfg.topics,
            qos: cfg.qos,
            retained: cfg.retained,
            extract: cfg.extract,
            metrics,
            message: None,
        })
    }
}

struct Port(u16);
struct Filter(String);
struct Level(QoS);
#[derive(Clone, Copy, PartialEq)]
enum Extract {
    Raw,
    Json,
    Sml,
    SmlHex,
    Message,
}

impl Extract {
    fn is_sml(self) -> bool {
        matches!(self, Self::Sml | Self::SmlHex)
    }
}
enum Retained {
    Ignore,
    Accept,
}

impl Config for Port {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)?.parse() {
            Ok(port @ 1..) => Some(Self(port)),
            _ => {
                c.error(errors, "expected a port from 1 to 65535");
                None
            }
        }
    }
}

impl Config for Filter {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let filter = c.scalar(errors)?;
        if filter.len() > MAX_TOPIC || filter.contains('\0') || !rumqttc::valid_filter(filter) {
            c.error(errors, "expected a valid MQTT filter of at most 1024 bytes");
            return None;
        }
        Some(Self(filter.into()))
    }
}

impl Config for Level {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "0" => Some(Self(QoS::AtMostOnce)),
            "1" => Some(Self(QoS::AtLeastOnce)),
            "2" => Some(Self(QoS::ExactlyOnce)),
            _ => {
                c.error(errors, "expected MQTT QoS 0, 1 or 2");
                None
            }
        }
    }
}

impl Config for Extract {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "RAW" => Some(Self::Raw),
            "JSON" => Some(Self::Json),
            "SML" => Some(Self::Sml),
            "SML_HEX" => Some(Self::SmlHex),
            _ => {
                c.error(
                    errors,
                    "expected RAW, JSON, SML, SML_HEX or MESSAGE extraction",
                );
                None
            }
        }
    }
}

impl Config for Retained {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "ignore" => Some(Self::Ignore),
            "accept" => Some(Self::Accept),
            _ => {
                c.error(errors, "expected ignore or accept");
                None
            }
        }
    }
}

impl Mqtt {
    /// Check cross-field constraints before opening a connection.
    pub fn validate(&self) -> Result<(), &'static str> {
        self.broker.validate()?;
        // Each mapping runs once per matching packet, regardless of filter overlap.
        if self.subscribe.len() > 32
            || self.subscribe.iter().map(|s| s.topics.len()).sum::<usize>() > 64
        {
            return Err("MQTT limit: 32 subscriptions and 64 filters per source");
        }
        if self
            .subscribe
            .iter()
            .map(|s| s.metrics.len())
            .sum::<usize>()
            > 256
        {
            return Err("expected at most 256 MQTT metric mappings per source");
        }
        let mut names = std::collections::BTreeSet::new();
        for message in self.subscribe.iter().filter_map(|s| s.message.as_ref()) {
            if !names.insert(&message.name) {
                return Err("duplicate MQTT message name within source");
            }
        }
        // Fixed header, packet id, then a length and QoS per distinct filter.
        if 7 + self
            .filters()
            .iter()
            .map(|f| f.path.len() + 3)
            .sum::<usize>()
            > MAX_PACKET
        {
            return Err("MQTT SUBSCRIBE exceeds packet limit");
        }
        Ok(())
    }

    fn filters(&self) -> Vec<SubscribeFilter> {
        let mut filters: Vec<SubscribeFilter> = Vec::new();
        for mapping in &self.subscribe {
            for Filter(path) in &mapping.topics {
                if let Some(filter) = filters.iter_mut().find(|f| &f.path == path) {
                    if mapping.qos.0 > filter.qos {
                        filter.qos = mapping.qos.0;
                    }
                } else {
                    filters.push(SubscribeFilter::new(path.clone(), mapping.qos.0));
                }
            }
        }
        filters
    }
}
