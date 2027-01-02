//! Directed message routes, separate from numeric measurement projection (ADR 0020).
use super::{Broker, MAX_PACKET, MAX_TOPIC, forward_transport, mesh_auth};
use crate::{Output, Plan, Source};
use bytes::Bytes;
use hdb_config::{Config, Cursor, Diagnostic, Errors, Fields, Record};
use rumqttc::{LastWill, MqttOptions, QoS};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    time::{Duration, SystemTime},
};

pub struct Target {
    broker: Broker,
    client_id: Option<String>,
    websocket: Option<String>,
    authentication: Option<Auth>,
    prepared: Option<Prepared>,
    pub(super) routes: Vec<Route>,
    pub(super) max_in_flight: usize,
    pub(super) will: Option<Will>,
    site: Diagnostic,
}
struct Prepared {
    options: MqttOptions,
    identity: Option<mesh_auth::Identity>,
}

pub(super) struct Route {
    source: String,
    pub(super) topic: String,
    pub(super) expiry: Option<Duration>,
}

fn literal(f: &mut Fields<'_>, errors: &mut Errors) -> Option<String> {
    let at = f.location("topic");
    let value = f.non_empty::<String>("topic", errors)?;
    if value.contains('\0') || value.len() > MAX_TOPIC || !rumqttc::valid_topic(&value) {
        at.error(errors, "expected literal MQTT topic of at most 1024 bytes");
        return None;
    }
    Some(value)
}
fn delivery(f: &mut Fields<'_>, errors: &mut Errors, retained: bool) {
    let at = f.location("qos");
    if f.read::<String>("qos", errors).is_some_and(|q| q != "1") {
        at.error(errors, "forwarding requires qos: 1");
    }
    let at = f.location("retain");
    if f.read::<bool>("retain", errors)
        .is_some_and(|r| r != retained)
    {
        at.error(
            errors,
            "expected retain: false for events and true for status and lastWill",
        );
    }
}
impl Config for Route {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let source = f.non_empty("source", errors);
        let topic = literal(&mut f, errors);
        let at = f.location("delivery");
        let expiry = match f.read::<String>("delivery", errors)?.as_str() {
            "event" => None,
            "state" => {
                let fallback = f.location("onExpire");
                if f.read::<String>("onExpire", errors)
                    .is_some_and(|s| s != "lastWill")
                {
                    fallback.error(errors, "expected lastWill");
                }
                Some(f.read::<super::publish::MaxAge>("expireAfter", errors)?.0)
            }
            _ => {
                at.error(errors, "expected event or state");
                return None;
            }
        };
        delivery(&mut f, errors, expiry.is_some());
        f.finish(errors);
        Some(Self {
            source: source?,
            topic: topic?,
            expiry,
        })
    }
}

pub(super) struct Will {
    pub(super) topic: String,
    body: BTreeMap<String, String>,
}
impl Will {
    pub(super) fn payload(&self) -> Vec<u8> {
        let mut fields = self.body.clone();
        for value in fields.values_mut() {
            if value == "$(NOW)" {
                *value = format!("{:.3}", jiff::Timestamp::now());
            }
        }
        // A map of strings has no fallible JSON members.
        serde_json::to_vec(&fields).expect("string-only last will")
    }
}
impl Config for Will {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let topic = literal(&mut f, errors);
        delivery(&mut f, errors, true);
        let at = f.location("payload");
        let body = f.read::<BTreeMap<String, String>>("payload", errors);
        f.finish(errors);
        let will = Self {
            topic: topic?,
            body: body?,
        };
        if !(1..=32).contains(&will.body.len())
            || will
                .body
                .iter()
                .any(|(k, v)| k.trim().is_empty() || k.len() > 64 || v.len() > 1024)
            || will.payload().len() > 8192
        {
            at.error(
                errors,
                "expected 1 to 32 short string fields and at most 8192 encoded bytes",
            );
            return None;
        }
        Some(will)
    }
}

struct Auth {
    public: String,
    private_file: PathBuf,
    public_file: Option<PathBuf>,
}
impl Config for Auth {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("type");
        if f.read::<String>("type", errors)
            .is_some_and(|s| s != "meshcore")
        {
            at.error(errors, "expected meshcore");
        }
        let at = f.location("publicKey");
        let public = f.non_empty::<String>("publicKey", errors)?;
        if public.len() != 64
            || !public
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_lowercase())
        {
            at.error(
                errors,
                "expected an uppercase hexadecimal observer ID (64 digits)",
            );
        }
        let at = f.location("privateKeyFile");
        let private_file = PathBuf::from(f.non_empty::<String>("privateKeyFile", errors)?);
        let public_file = f
            .read::<Option<String>>("publicKeyFile", errors)?
            .map(PathBuf::from);
        if !private_file.is_absolute() || public_file.as_ref().is_some_and(|p| !p.is_absolute()) {
            at.error(errors, "expected absolute paths to mounted identity files");
        }
        f.finish(errors);
        Some(Self {
            public,
            private_file,
            public_file,
        })
    }
}

fn ws_url(broker: &Broker, path: &str) -> Option<String> {
    if !broker.mqtt_tls
        || !path.starts_with('/')
        || path.starts_with("//")
        || path.len() > 1024
        || !path
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/._~-".contains(&b))
        || path.split('/').any(|p| matches!(p, "." | ".."))
    {
        return None;
    }
    let host = &broker.mqtt_host;
    let authority = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let url = format!("wss://{authority}:{}{path}", broker.port());
    url.parse::<hyper::Uri>()
        .ok()
        .filter(|uri| uri.path() == path && uri.port_u16() == Some(broker.port()))
        .map(|_| url)
}
impl Record for Target {
    fn decode_fields(mut f: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let at = f.location("mqttHost");
        let mut broker = Broker::read(&mut f, errors)?;
        if let Err(why) = broker.validate() {
            at.error(errors, why);
        }
        let at = f.location("mqttClientId");
        let client_id = f.read::<Option<String>>("mqttClientId", errors)?;
        if client_id.as_ref().is_some_and(|s| {
            s.trim().is_empty() || s.len() > 128 || s.chars().any(char::is_control)
        }) {
            at.error(errors, "expected a nonblank MQTT client ID up to 128 bytes");
        }
        let at = f.location("mqttTransport");
        let websocket = match f
            .read::<Option<String>>("mqttTransport", errors)?
            .as_deref()
        {
            Some("websocket") => {
                broker.mqtt_port.get_or_insert(super::Port(443));
                let path = f.read_or("mqttPath", errors, || "/".to_owned())?;
                let url = ws_url(&broker, &path);
                if url.is_none() {
                    at.error(
                        errors,
                        "websocket requires mqttTls: true and a simple absolute path",
                    );
                }
                url
            }
            Some("tcp") | None => None,
            _ => {
                at.error(errors, "expected tcp or websocket");
                return None;
            }
        };
        let at = f.location("authentication");
        let authentication = f.read::<Option<Auth>>("authentication", errors)?;
        if authentication.is_some()
            && (websocket.is_none()
                || broker.mqtt_username.is_some()
                || broker.mqtt_password.is_some()
                || broker.mqtt_host.ends_with('.')
                || broker.mqtt_host.parse::<std::net::IpAddr>().is_ok())
        {
            at.error(
                errors,
                "MeshCore requires a DNS host, verified WSS and no static credentials",
            );
        }
        let at = f.location("maxInFlight");
        let limit = f
            .read_or::<String>("maxInFlight", errors, || "32".into())?
            .parse::<usize>()
            .ok()
            .filter(|n| (1..=32).contains(n));
        if limit.is_none() {
            at.error(errors, "expected 1 to 32 outstanding events");
        }
        let will = f.read("lastWill", errors);
        let at = f.location("forward");
        let routes = f.non_empty::<Vec<Route>>("forward", errors);
        f.finish(errors);
        let routes = routes?;
        if routes.len() > 32 {
            at.error(errors, "expected at most 32 forward rules per output");
        }
        let site = Diagnostic {
            file: at.file.into(),
            line: at.node.line,
            column: at.node.column,
            path: at.path,
            message: "invalid MQTT forwarding target",
        };
        Some(Self {
            broker,
            client_id,
            websocket,
            authentication,
            prepared: None,
            routes,
            max_in_flight: limit?,
            will: will?,
            site,
        })
    }
}

impl Target {
    pub(crate) async fn prepare(&mut self) -> Result<(), &'static str> {
        let identity = if let Some(a) = &self.authentication {
            let (public, file, check) = (
                a.public.clone(),
                a.private_file.clone(),
                a.public_file.clone(),
            );
            Some(
                tokio::task::spawn_blocking(move || {
                    if let Some(path) = check {
                        use std::io::Read;
                        let mut value = String::new();
                        let error = "cannot validate MeshCore public key file";
                        if !path.is_file() {
                            return Err(error);
                        }
                        std::fs::File::open(path)
                            .and_then(|f| f.take(129).read_to_string(&mut value))
                            .map_err(|_| error)?;
                        if value.len() > 128 || !value.trim().eq_ignore_ascii_case(&public) {
                            return Err(error);
                        }
                    }
                    mesh_auth::load(&public, &file)
                })
                .await
                .map_err(|_| "cannot load MeshCore identity")??,
            )
        } else {
            None
        };
        let mut options = if let Some(url) = self.websocket.clone() {
            let nonce = getrandom::u64().map_err(|_| "cannot generate MQTT client id")?;
            let mut opts = tokio::task::spawn_blocking(move || {
                MqttOptions::try_websocket_with_default_tls(format!("hdb{nonce:016x}"), url)
            })
            .await
            .map_err(|_| "MQTT WSS setup failed")?
            .map_err(|_| "cannot configure verified WSS")?;
            opts.set_keep_alive(10)
                .set_max_packet_size(MAX_PACKET - 5, MAX_PACKET)
                .set_read_batch_size(1);
            if let (Some(u), Some(p)) = (&self.broker.mqtt_username, &self.broker.mqtt_password) {
                opts.set_credentials(u.clone(), p.clone());
            }
            opts
        } else {
            self.broker.options().await?
        };
        if let Some(id) = &self.client_id {
            options.set_client_id(id.clone());
        }
        options
            .set_clean_session(true)
            .set_inflight(self.max_in_flight as u16);
        self.prepared = Some(Prepared { options, identity });
        Ok(())
    }
    pub(super) async fn options(&self) -> Result<MqttOptions, &'static str> {
        let prepared = self
            .prepared
            .as_ref()
            .ok_or("unprepared forwarding connection")?;
        let mut options = prepared.options.clone();
        if let (Some(a), Some(identity)) = (&self.authentication, &prepared.identity) {
            let now = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_err(|_| "invalid system clock")?
                .as_secs();
            options.set_credentials(
                format!("v1_{}", a.public),
                identity.token(&self.broker.mqtt_host.to_ascii_lowercase(), now)?,
            );
        }
        if let Some(w) = &self.will {
            options.set_last_will(LastWill::new(
                w.topic.clone(),
                w.payload(),
                QoS::AtLeastOnce,
                true,
            ));
        }
        Ok(options)
    }
    pub(super) fn renewal(&self) -> Option<Duration> {
        self.authentication
            .as_ref()
            .map(|_| Duration::from_secs(23 * 3600))
    }
}

// Output ownership is checked for the whole plan, including the Last Will.
// A status route is the only permitted co-owner of its own connection's Will.
pub(crate) fn validate(plan: &Plan) -> Result<(), Diagnostic> {
    let mut seen = HashSet::new();
    let mut clients = HashSet::new();
    for component in &plan.outputs {
        let Output::Forward(t) = &component.config else {
            continue;
        };
        let error = |message| Diagnostic {
            message,
            ..t.site.clone()
        };
        let endpoint = t.broker.endpoint();
        if let Some(id) = &t.client_id
            && !clients.insert((endpoint.clone(), id))
        {
            return Err(error(
                "duplicate MQTT forwarding client ID on same endpoint",
            ));
        }
        let mut status = false;
        let mut destinations = Vec::new();
        for r in &t.routes {
            let input = r
                .source
                .split_once('.')
                .and_then(|(id, name)| {
                    plan.sources.iter().find_map(|s| {
                        let Source::Mqtt(m) = &s.config else {
                            return None;
                        };
                        if s.id != id {
                            return None;
                        }
                        m.subscribe
                            .iter()
                            .find(|sub| sub.message.as_ref().is_some_and(|v| v.name == name))
                    })
                })
                .ok_or_else(|| error("expected an existing source.message subscription"))?;
            if r.expiry.is_some() {
                if status || t.will.as_ref().is_none_or(|w| w.topic != r.topic) {
                    return Err(error(
                        "expected one status route with matching lastWill topic",
                    ));
                }
                status = true;
            }
            if let Some(auth) = &t.authentication {
                let (kind, suffix) = if r.expiry.is_some() {
                    ("meshcoreStatus", "status")
                } else {
                    ("meshcorePacket", "packets")
                };
                let observer = &auth.public;
                if input.message.as_ref().and_then(|m| m.validator())
                    != Some((kind, observer.as_str()))
                    || input.topics[0].0 != format!("meshcore/{observer}/{suffix}")
                    || !mesh_topic(&r.topic, observer, suffix)
                {
                    return Err(error(
                        "MeshCore forwarding requires matching observer topics, delivery and origin validator",
                    ));
                }
            }
            destinations.push(r.topic.as_str());
        }
        if let Some(w) = &t.will
            && !status
        {
            destinations.push(&w.topic);
        }
        if let Some(auth) = &t.authentication {
            let Some(w) = &t.will else {
                return Err(error("MeshCore requires an offline lastWill"));
            };
            if !status
                || w.body.get("origin_id") != Some(&auth.public)
                || w.body.get("status").map(String::as_str) != Some("offline")
                || w.body.get("origin").is_none_or(|s| s.trim().is_empty())
                || w.body.get("timestamp").map(String::as_str) != Some("$(NOW)")
                || destinations
                    .iter()
                    .any(|topic| topic.split('/').nth(1) != w.topic.split('/').nth(1))
            {
                return Err(error(
                    "MeshCore requires matching region, status and offline identity with timestamp",
                ));
            }
        }
        for topic in destinations {
            let levels = topic.split('/').collect::<Vec<_>>();
            for source in &plan.sources {
                let Source::Mqtt(m) = &source.config else {
                    continue;
                };
                if endpoint == m.broker.endpoint()
                    && m.subscribe
                        .iter()
                        .flat_map(|x| &x.topics)
                        .any(|filter| super::mapping::overlaps(&filter.0, &levels))
                {
                    return Err(error(
                        "MQTT forward topic matches a local subscription on the same endpoint",
                    ));
                }
            }
            let conflict = plan.outputs.iter().any(|o| match &o.config {
                Output::State(s) => s.owns(&t.broker, topic),
                Output::Mqtt(m) => {
                    endpoint == m.broker.endpoint()
                        && m.routes.iter().any(|r| r.name.as_deref() == Some(topic))
                }
                _ => false,
            });
            if conflict || !seen.insert((endpoint.clone(), topic)) {
                return Err(error("duplicate MQTT output topic"));
            }
        }
    }
    Ok(())
}
fn mesh_topic(topic: &str, observer: &str, suffix: &str) -> bool {
    let mut parts = topic.split('/');
    parts.next() == Some("meshcore")
        && parts
            .next()
            .is_some_and(|r| r.len() == 3 && r.bytes().all(|b| b.is_ascii_uppercase()))
        && parts.next() == Some(observer)
        && parts.next() == Some(suffix)
        && parts.next().is_none()
}

#[derive(Default)]
pub(crate) struct Router {
    senders: Vec<forward_transport::Sender>,
    routes: HashMap<String, Vec<(usize, usize)>>,
}
impl Router {
    pub(crate) fn add(
        &mut self,
        target: Target,
    ) -> (forward_transport::Session, forward_transport::Stats) {
        for (i, r) in target.routes.iter().enumerate() {
            self.routes
                .entry(r.source.clone())
                .or_default()
                .push((self.senders.len(), i));
        }
        let (tx, worker, stats) = forward_transport::channel(target);
        self.senders.push(tx);
        (worker, stats)
    }
    pub(crate) fn send(&self, source: &str, name: &str, payload: Bytes) {
        if let Some(routes) = self.routes.get(&format!("{source}.{name}")) {
            for &(output, route) in routes {
                self.senders[output].send(route, payload.clone());
            }
        }
    }
}
