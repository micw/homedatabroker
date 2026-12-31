//! Ecowitt push stations (ADR 0017). Request data never defines labels or names.
mod weather;
use crate::{
    Output, Plan, Source,
    measurement::{Labels, Measurement, MeasurementBatch, MetricKey, MetricName, SourceId},
    runtime::push,
};
use hdb_config::{Config, Cursor, Diagnostic, Errors, Fields, Record};
use hyper::{StatusCode, header};
use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
    time::{Instant, SystemTime},
};
use subtle::ConstantTimeEq;

#[derive(Clone, Copy, PartialEq, Eq)]
enum UnitSystem {
    Metric,
    Imperial,
}
impl Config for UnitSystem {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "metric" => Some(Self::Metric),
            "imperial" => Some(Self::Imperial),
            _ => {
                c.error(errors, "expected metric or imperial");
                None
            }
        }
    }
}

pub struct Ecowitt {
    units: UnitSystem,
    pub(crate) listen: SocketAddr,
    pub(crate) path: String,
    stations: Vec<Station>,
    site: Diagnostic,
}
struct Passkey([u8; 256]);
impl Passkey {
    fn new(s: &str) -> Option<Self> {
        if s.trim().is_empty() || s.len() > 256 || s.chars().any(char::is_control) {
            return None;
        }
        let mut bytes = [0; 256];
        bytes[..s.len()].copy_from_slice(s.as_bytes());
        Some(Self(bytes))
    }
}
impl Config for Passkey {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        Self::new(c.scalar(errors)?).or_else(|| {
            c.error(
                errors,
                "expected a nonblank passkey up to 256 bytes without controls",
            );
            None
        })
    }
}
#[derive(Config)]
struct Station {
    passkey: Passkey,
    labels: Labels,
}

impl Record for Ecowitt {
    fn decode_fields(mut f: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let at = f.location("listen");
        let listen = f.read::<String>("listen", errors).and_then(|s| {
            s.parse::<SocketAddr>()
                .ok()
                .filter(|a| a.port() != 0)
                .or_else(|| {
                    at.error(errors, "expected an IP address and nonzero port");
                    None
                })
        });
        let location = f.location("path");
        let path = f
            .read_or("path", errors, || String::from("/data/report/"))
            .and_then(|s| {
                push::path(&s).map(str::to_owned).or_else(|| {
                    location.error(errors, "expected an absolute literal HTTP path");
                    None
                })
            });
        let units = f.read_or("unitSystem", errors, || UnitSystem::Metric);
        let single_at = f.location("passkey");
        let at = f.location("stations");
        let single = f.read::<Option<Passkey>>("passkey", errors);
        let list = f.take("stations");
        f.finish(errors);
        let stations = match (single?, list) {
            (Some(passkey), None) => vec![Station {
                passkey,
                labels: Labels::new(),
            }],
            (None, Some(entries)) => {
                let items = entries.items(errors)?;
                if !(1..=64).contains(&items.len()) {
                    entries.error(errors, "expected 1 to 64 stations");
                    return None;
                }
                let mut result = Vec::<Station>::new();
                for (i, item) in items.iter().enumerate() {
                    let site = entries.child(item, format!("{}[{i}]", entries.path));
                    let Some(s) = Station::decode(site.clone(), errors) else {
                        continue;
                    };
                    if s.labels.is_empty()
                        || s.labels.len() > 16
                        || !crate::http::valid_labels(&s.labels)
                        || s.labels.iter().any(|(k, v)| {
                            k.trim().is_empty()
                                || k.starts_with("__")
                                || k.len() > 256
                                || v.len() > 256
                                || crate::java_blank(v)
                                || v.chars().any(char::is_control)
                        })
                    {
                        site.error(
                            errors,
                            "expected 1 to 16 valid nonempty station labels up to 256 bytes",
                        );
                    }
                    if result.iter().any(|prev| prev.passkey.0 == s.passkey.0) {
                        site.error(errors, "duplicate station passkey");
                    }
                    if result.iter().any(|prev| prev.labels == s.labels) {
                        site.error(errors, "duplicate station labels");
                    }
                    result.push(s);
                }
                if result.len() != items.len() {
                    return None;
                }
                result
            }
            _ => {
                at.error(errors, "provide exactly one of passkey or stations");
                return None;
            }
        };
        let at = if stations[0].labels.is_empty() {
            single_at
        } else {
            at
        };
        let site = Diagnostic {
            file: at.file.into(),
            line: at.node.line,
            column: at.node.column,
            path: at.path,
            message: "output mapping loses Ecowitt station identity",
        };
        Some(Self {
            units: units?,
            listen: listen?,
            path: path?,
            stations,
            site,
        })
    }
}

// Station labels must survive projection, including on one-station routes.
// A console line or a static MQTT topic cannot distinguish multiple stations.
pub(crate) fn validate_routes(plan: &Plan) -> Result<(), Diagnostic> {
    let stations: BTreeMap<_, _> = plan
        .sources
        .iter()
        .filter_map(|s| match &s.config {
            Source::Ecowitt(eco) => Some((s.id.as_str(), eco)),
            _ => None,
        })
        .collect();
    if stations.is_empty() {
        return Ok(());
    }
    let check_plain = |id: &str| {
        if let Some(eco) = stations.get(id)
            && eco.stations.len() > 1
        {
            return Err(eco.site.clone());
        }
        Ok(())
    };
    // A second output ID is not a second database. Treat the same normalized
    // URL as one namespace even if the configured credentials differ.
    let mut destinations = BTreeMap::new();
    let mut rules = 0;
    for out in &plan.outputs {
        match &out.config {
            Output::Mqtt(m) => {
                for r in &m.routes {
                    check_plain(r.source_id())?;
                }
            }
            Output::Console(c) => {
                for r in &c.metrics {
                    if let Some((id, _)) = r.source.split_once('.') {
                        check_plain(id)?;
                    }
                }
            }
            Output::OpenMetrics(http) => {
                let seen = destinations
                    .entry(http.destination())
                    .or_insert_with(HashSet::new);
                for r in &http.metrics {
                    let Some(eco) = stations.get(r.source_id()) else {
                        continue;
                    };
                    rules += 1;
                    if rules > 512 || r.labels.len() > 16 {
                        return Err(Diagnostic {
                            message: "Ecowitt output exceeds rule or label limit",
                            ..eco.site.clone()
                        });
                    }
                    let unit = eco.units.unit(r.metric_name()).ok_or_else(|| Diagnostic {
                        message: "unknown Ecowitt measurement; use normalized names without wire suffixes",
                        ..eco.site.clone()
                    })?;
                    let name = r.name.as_deref().unwrap_or_else(|| r.metric_name());
                    for station in &eco.stations {
                        if (!r.inherit_labels && !station.labels.is_empty())
                            || station.labels.keys().any(|k| r.labels.contains_key(k))
                        {
                            return Err(eco.site.clone());
                        }
                        if station
                            .labels
                            .get("unit")
                            .or_else(|| r.labels.get("unit"))
                            .is_some_and(|label| label != unit)
                        {
                            return Err(Diagnostic {
                                message: "Ecowitt unit label conflicts with unitSystem",
                                ..eco.site.clone()
                            });
                        }
                        // Match the HTTP encoder: blank labels are not on the wire.
                        let labels: BTreeMap<_, _> = station
                            .labels
                            .iter()
                            .chain(&r.labels)
                            .filter(|(k, v)| !crate::java_blank(k) && !crate::java_blank(v))
                            .collect();
                        if !seen.insert((name, labels)) {
                            return Err(Diagnostic {
                                message: "duplicate Ecowitt output series",
                                ..eco.site.clone()
                            });
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

impl Ecowitt {
    pub(crate) fn report(
        &self,
        id: &str,
        headers: &header::HeaderMap,
        bytes: &[u8],
    ) -> Result<MeasurementBatch, StatusCode> {
        let received_at = Instant::now();
        let timestamp = SystemTime::now();
        let mut types = headers.get_all(header::CONTENT_TYPE).iter();
        let media = types
            .next()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(';').next());
        if !media.is_some_and(|s| {
            s.trim()
                .eq_ignore_ascii_case("application/x-www-form-urlencoded")
        }) || types.next().is_some()
            || headers.contains_key(header::CONTENT_ENCODING)
        {
            return Err(StatusCode::UNSUPPORTED_MEDIA_TYPE);
        }
        let mut fields = form(bytes).ok_or(StatusCode::BAD_REQUEST)?;
        let key = fields
            .remove("PASSKEY")
            .and_then(|k| Passkey::new(&k))
            .ok_or(StatusCode::FORBIDDEN)?;
        let mut selected = None;
        for station in &self.stations {
            if bool::from(key.0.ct_eq(&station.passkey.0)) {
                selected = Some(station);
            }
        }
        let station = selected.ok_or(StatusCode::FORBIDDEN)?;
        let values = weather::decode(&fields, self.units);
        if values.is_empty() {
            return Err(StatusCode::BAD_REQUEST);
        }
        let measurements = values
            .into_iter()
            .map(|(name, value, unit)| Measurement {
                key: MetricKey {
                    source: SourceId(id.into()),
                    name: MetricName(name.into()),
                    labels: station.labels.clone(),
                },
                value,
                unit: (!unit.is_empty()).then(|| unit.into()),
                timestamp,
            })
            .collect();
        Ok(MeasurementBatch {
            received_at,
            measurements,
        })
    }
}

fn form(bytes: &[u8]) -> Option<BTreeMap<String, String>> {
    let mut fields = BTreeMap::new();
    for pair in bytes.split(|&b| b == b'&').filter(|p| !p.is_empty()) {
        if fields.len() == 256 {
            return None;
        }
        let mut parts = pair.splitn(2, |&b| b == b'=');
        let key = unescape(parts.next()?)?;
        let value = unescape(parts.next()?)?;
        if key.is_empty()
            || key.len() > 128
            || key.chars().any(char::is_control)
            || value.len() > 1024
            || fields.insert(key, value).is_some()
        {
            return None;
        }
    }
    Some(fields)
}
// Do not accept replacement characters or malformed escapes in credentials.
fn unescape(raw: &[u8]) -> Option<String> {
    let mut data = Vec::with_capacity(raw.len());
    let mut bytes = raw.iter().copied();
    while let Some(b) = bytes.next() {
        data.push(match b {
            b'+' => b' ',
            b'%' => {
                let a = char::from(bytes.next()?).to_digit(16)?;
                let b = char::from(bytes.next()?).to_digit(16)?;
                (a * 16 + b) as u8
            }
            x => x,
        });
    }
    String::from_utf8(data).ok()
}

#[test]
fn forms_are_strict_and_bounded() {
    assert_eq!(
        form(b"PASSKEY=A%2bb+c%3D&tempf=32").unwrap()["PASSKEY"],
        "A+b c="
    );
    for bad in ["PASSKEY=k&%50ASSKEY=k", "a=%FF", "a=%", "a=%xz", "=1", "k"] {
        assert!(form(bad.as_bytes()).is_none());
    }
    let fields = (0..256).map(|i| format!("k{i}=1&")).collect::<String>();
    assert_eq!(form(fields.as_bytes()).unwrap().len(), 256);
    assert!(form(format!("{fields}overflow=1").as_bytes()).is_none());
}
