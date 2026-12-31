//! Bounded dotted-key index shared by all JSON subscriptions for a packet.
use super::MAX_FIELD;
use hdb_config::{Config, Cursor, Errors};
use jiff::{fmt::temporal::Pieces, tz::TimeZone};
use serde_json::value::RawValue;
use std::{collections::BTreeMap, time::SystemTime};

#[derive(Clone)]
pub(super) struct TimeField(String);

pub(super) fn path(text: &str) -> Option<&str> {
    let path = text.strip_prefix("$.").unwrap_or(text);
    (!path.contains(['(', ')']) && path.split('.').all(|part| !part.trim().is_empty()))
        .then_some(path)
}

impl Config for TimeField {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let text = c.scalar(errors)?;
        if text.len() <= MAX_FIELD
            && let Some(path) = text
                .strip_prefix("$(JSON:")
                .and_then(|s| s.strip_suffix(')'))
            && let Some(path) = self::path(path)
        {
            return Some(Self(path.into()));
        }
        c.error(errors, "expected a single $(JSON:field) time selector");
        None
    }
}

fn device_time(text: &str, zone: &TimeZone) -> Option<SystemTime> {
    // Jiff also accepts compact dates, offsets beyond ISO's civil range and
    // clamps :60 to :59. A bad device clock must not invent an observation time.
    if !matches!(text.as_bytes().get(10), Some(b'T' | b't'))
        || text.as_bytes().get(13) != Some(&b':')
        || text.get(16..19) == Some(":60")
    {
        return None;
    }
    // Do not let Jiff round fractional offset seconds before checking the range.
    let clock = text.get(11..)?.split('[').next()?;
    if let Some((_, offset)) = clock.split_once(['+', '-', '−'])
        && offset.contains(['.', ','])
    {
        return None;
    }
    let parts = Pieces::parse(text).ok()?;
    let dt = parts.date().to_datetime(parts.time()?);
    // Explicit offsets win. Avoid looking up arbitrary zone names from the wire.
    let stamp = match parts.offset() {
        Some(offset) if offset.to_numeric_offset().seconds().abs() <= 18 * 3600 => {
            offset.to_numeric_offset().to_timestamp(dt)
        }
        Some(_) => return None,
        None if parts.time_zone_annotation().is_none() => zone.to_timestamp(dt),
        None => return None,
    };
    stamp.ok()?.try_into().ok()
}

#[test]
fn berlin_gap_overlap_and_absolute_instants() {
    let berlin = TimeZone::get("Europe/Berlin").unwrap();
    for (device, utc) in [
        ("2024-03-31T02:30:00", "2024-03-31T01:30:00Z"),
        ("2024-10-27T02:30:00", "2024-10-27T00:30:00Z"),
        ("2024-10-27T02:30:00+01:00", "2024-10-27T01:30:00Z"),
        ("2024-07-01T10:00:00.123Z", "2024-07-01T10:00:00.123Z"),
    ] {
        assert_eq!(
            device_time(device, &berlin).unwrap(),
            SystemTime::try_from(utc.parse::<jiff::Timestamp>().unwrap()).unwrap()
        );
    }
    for bad in [
        "2024-01-01",
        "2024-02-31T09:00:00",
        "1700000000",
        "bad",
        "2024-01-01T10:00:60Z",
        "2024-01-01T10:00:60",
        "2024-01-01T10:00:00+24:00",
        "2024-01-01T10:00:00-18:01",
        "2024-01-01T10:00:00+18:00:00.1",
        "2024-01-01T10:00:00-18:00:00.1",
    ] {
        assert_eq!(device_time(bad, &berlin), None);
    }
}

#[derive(Default)]
pub(super) struct Fields(BTreeMap<String, Option<String>>);

impl Fields {
    pub(super) fn parse(text: &str) -> Option<Self> {
        let mut fields = Self::default();
        fields.visit(serde_json::from_str(text).ok()?, String::new(), 0)?;
        Some(fields)
    }

    fn visit(&mut self, raw: &RawValue, path: String, depth: usize) -> Option<()> {
        if depth > 24 || path.len() > MAX_FIELD {
            return None;
        }
        let child = |key: &str| {
            if depth == 0 {
                key.to_owned()
            } else {
                format!("{path}.{key}")
            }
        };
        let text = raw.get();
        match text.as_bytes().first()? {
            b'{' => {
                let object: BTreeMap<String, &RawValue> = serde_json::from_str(text).ok()?;
                for (key, value) in object {
                    self.visit(value, child(&key), depth + 1)?;
                }
            }
            b'[' => {
                let array: Vec<&RawValue> = serde_json::from_str(text).ok()?;
                for (index, value) in array.into_iter().enumerate() {
                    self.visit(value, child(&(index + 1).to_string()), depth + 1)?;
                }
            }
            _ => {
                // Count every scalar path before numeric filtering. Even an ignored
                // value must not hide a collision with another dotted key.
                let key = if depth == 0 { "VALUE".into() } else { path };
                if self.0.len() >= 256 {
                    return None;
                }
                let value: String = if text.starts_with('"') {
                    serde_json::from_str(text).ok()?
                } else {
                    text.into()
                };
                let value = (text != "null" && value.len() <= MAX_FIELD).then_some(value);
                if self.0.insert(key, value).is_some() {
                    return None;
                }
            }
        }
        Some(())
    }

    pub(super) fn get(&self, path: &str) -> Option<&str> {
        self.0.get(path)?.as_deref()
    }

    pub(super) fn timestamp(&self, selector: &TimeField) -> Option<SystemTime> {
        device_time(self.get(&selector.0)?, &TimeZone::system())
    }

    pub(super) fn scalars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .iter()
            .filter_map(|(key, value)| Some((key.as_str(), value.as_deref()?)))
    }

    pub(super) fn numbers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.scalars()
            .filter(|(_, value)| value.parse::<crate::measurement::Value>().is_ok())
    }
}
