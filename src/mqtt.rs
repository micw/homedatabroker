//! MQTT 3.1.1 RAW and JSON input. One PUBLISH is one acquisition, even when
//! several subscription mappings match. Remote state never gates readiness.
mod connection;
mod json;
mod mapping;
#[cfg(test)]
mod tests;

pub use connection::run;

use hdb_config::{Config, Cursor, Errors};
use mapping::{LabelTemplates, Template};
use rumqttc::{QoS, SubscribeFilter, tokio_rustls::rustls::pki_types::ServerName};

const MAX_TOPIC: usize = 1024;
const MAX_FIELD: usize = 256;
const MAX_PACKET: usize = 64 * 1024;

#[derive(Config)]
pub struct Mqtt {
    #[config(non_empty)]
    mqtt_host: String,
    mqtt_port: Option<Port>,
    #[config(default = false)]
    mqtt_tls: bool,
    mqtt_username: Option<String>,
    mqtt_password: Option<String>,
    #[config(non_empty)]
    subscribe: Vec<Subscription>,
}

#[derive(Config)]
struct Subscription {
    #[config(non_empty)]
    topics: Vec<Filter>,
    #[config(default = Level(QoS::ExactlyOnce))]
    qos: Level,
    #[config(default = Retained::Ignore)]
    retained: Retained,
    #[config(default = Extract::Raw)]
    extract: Extract,
    time: Option<json::TimeField>,
    metric: Template,
    #[config(default = Template::value())]
    value: Template,
    #[config(default = Template::default())]
    unit: Template,
    #[config(default = LabelTemplates::default())]
    labels: LabelTemplates,
}

struct Port(u16);
struct Filter(String);
struct Level(QoS);
#[derive(Clone, Copy, PartialEq)]
enum Extract {
    Raw,
    Json,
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
            _ => {
                c.error(errors, "expected RAW or JSON extraction");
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
        ServerName::try_from(self.mqtt_host.as_str()).map_err(|_| "invalid mqttHost")?;
        if self
            .mqtt_username
            .as_ref()
            .is_some_and(|s| s.contains('\0') || s.len() > 4096)
            || self.mqtt_password.as_ref().is_some_and(|s| s.len() > 4096)
        {
            return Err("invalid MQTT credentials or credential longer than 4096 bytes");
        }
        // Each mapping runs once per matching packet, regardless of filter overlap.
        if self.subscribe.len() > 32
            || self.subscribe.iter().map(|s| s.topics.len()).sum::<usize>() > 64
        {
            return Err("MQTT limit: 32 mappings and 64 filters per source");
        }
        for mapping in &self.subscribe {
            mapping.validate()?;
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
