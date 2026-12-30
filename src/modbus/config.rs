use super::{Endpoint, Modbus, Protocol};
use crate::{measurement::Value, runtime::schedule::Schedule};
use hdb_config::{Config, Cursor, Errors, Fields};
use std::str::FromStr;

struct Number<T>(T);

impl<T: FromStr> Config for Number<T> {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        c.scalar(errors)?.parse().ok().map(Self).or_else(|| {
            c.error(errors, "expected an integer in range");
            None
        })
    }
}

struct Connection {
    host: String,
    port: u16,
}

impl Config for Connection {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("host");
        let host = f.non_empty::<String>("host", errors);
        if host.as_ref().is_some_and(|s| {
            s.len() > 256 || s.chars().any(|c| c.is_control() || c.is_whitespace())
        }) {
            at.error(
                errors,
                "expected a host of at most 256 bytes without whitespace",
            );
        }
        let at = f.location("port");
        let port = f.read_or::<Number<u16>>("port", errors, || Number(502));
        if matches!(port, Some(Number(0))) {
            at.error(errors, "expected a port from 1 to 65535");
        }
        f.finish(errors);
        Some(Self {
            host: host?,
            port: port?.0,
        })
    }
}

impl Modbus {
    pub(crate) fn decode(kind: &str, mut fields: Fields<'_>, errors: &mut Errors) -> Option<Self> {
        let protocol = match kind {
            "modbus-tcp" => Protocol::Tcp,
            "modbus-udp" => Protocol::Udp,
            _ => return None,
        };
        let connection = fields.read::<Connection>("connection", errors);
        let unit = fields.read_or::<Number<u8>>("unitId", errors, || Number(0));
        let at = fields.location("cron");
        let schedule = fields.read::<String>("cron", errors).and_then(|s| {
            Schedule::parse(&s).or_else(|| {
                at.error(
                    errors,
                    "expected *, n, */step or n/step followed by five stars",
                );
                None
            })
        });
        let at = fields.location("metrics");
        let metrics = fields.non_empty::<Vec<Metric>>("metrics", errors);
        if metrics.as_ref().is_some_and(|m| m.len() > 256) {
            at.error(errors, "expected at most 256 Modbus metrics");
        }
        fields.finish(errors);
        let conn = connection?;
        Some(Self {
            endpoint: Endpoint {
                protocol,
                host: conn.host,
                port: conn.port,
            },
            unit: unit?.0,
            schedule: schedule?,
            metrics: metrics?,
        })
    }
}

pub(super) struct Metric {
    pub id: String,
    pub unit: Option<String>,
    pub register: u16,
    pub format: Format,
    pub scale: i16,
}

impl Config for Metric {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        let mut f = c.fields(errors)?;
        let at = f.location("id");
        let id = f.non_empty::<String>("id", errors);
        if id.as_ref().is_some_and(|s| s.len() > 256) {
            at.error(errors, "Modbus metric id exceeds 256 bytes");
        }
        let at = f.location("unit");
        let unit = f.read::<Option<String>>("unit", errors);
        if let Some(Some(s)) = &unit
            && s.len() > 256
        {
            at.error(errors, "Modbus unit exceeds 256 bytes");
        }
        let at = f.location("type");
        if f.read::<String>("type", errors)
            .is_some_and(|t| t != "input")
        {
            at.error(errors, "expected input register");
        }
        let format = f.read::<Format>("format", errors);
        let at = f.location("register");
        let register = f.read::<Number<u16>>("register", errors);
        if let (Some(format), Some(Number(address))) = (&format, &register)
            && address.checked_add(format.words() - 1).is_none()
        {
            at.error(errors, "register span exceeds 65535");
        }
        let at = f.location("scale");
        let scale = f.read_or::<Number<i16>>("scale", errors, || Number(0));
        if let Some(Number(n)) = scale
            && !(-1024..=1024).contains(&n)
        {
            at.error(errors, "expected a decimal exponent from -1024 to 1024");
        }
        f.finish(errors);
        Some(Self {
            id: id?,
            unit: unit?,
            register: register?.0,
            format: format?,
            scale: scale?.0,
        })
    }
}

#[derive(Clone, Copy)]
pub(super) enum Format {
    Int16,
    Uint16,
    Int32,
    Uint32,
}

impl Config for Format {
    fn decode(c: Cursor<'_>, errors: &mut Errors) -> Option<Self> {
        match c.scalar(errors)? {
            "int16" => Some(Self::Int16),
            "uint16" => Some(Self::Uint16),
            "int32" => Some(Self::Int32),
            "uint32" => Some(Self::Uint32),
            _ => {
                c.error(errors, "expected int16, uint16, int32 or uint32");
                None
            }
        }
    }
}

impl Format {
    pub fn words(self) -> u16 {
        match self {
            Self::Int16 | Self::Uint16 => 1,
            Self::Int32 | Self::Uint32 => 2,
        }
    }
    pub fn decode_value(self, bytes: &[u8], scale: i16) -> Option<Value> {
        let coefficient = match self {
            Self::Int16 => i64::from(i16::from_be_bytes(bytes.try_into().ok()?)),
            Self::Uint16 => i64::from(u16::from_be_bytes(bytes.try_into().ok()?)),
            Self::Int32 => i64::from(i32::from_be_bytes(bytes.try_into().ok()?)),
            Self::Uint32 => i64::from(u32::from_be_bytes(bytes.try_into().ok()?)),
        };
        Value::scaled_register(coefficient, scale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Format::*;
    #[test]
    fn java_vectors_and_asymmetric_words() {
        for (format, expected) in [
            (Int16, [-1, -32768, 32767, 1]),
            (Uint16, [65535, 32768, 32767, 1]),
            (Int32, [-1, -2147483648, 2147483647, 1]),
            (Uint32, [4294967295_i64, 2147483648, 2147483647, 1]),
        ] {
            let width = usize::from(format.words()) * 2;
            let mut min = vec![0; width];
            min[0] = 0x80;
            let mut max = vec![0xff; width];
            max[0] = 0x7f;
            let mut one = vec![0; width];
            one[width - 1] = 1;
            for (bytes, want) in [vec![0xff; width], min, max, one].into_iter().zip(expected) {
                assert_eq!(format.decode_value(&bytes, 0), Some(Value::from(want)));
            }
            assert!(format.decode_value(&[0; 3], 0).is_none());
        }
        assert_eq!(
            Uint32
                .decode_value(&[0x01, 0x02, 0x03, 0x04], -2)
                .unwrap()
                .to_string(),
            "169090.60"
        );
        assert_eq!(
            Int16.decode_value(&[0xff, 0xff], 1).unwrap().to_string(),
            "-10"
        );
    }
    #[test]
    fn defaults_and_offset_cron_are_decoded_offline() {
        let root=hdb_config::yaml::parse("connection: {host: example.invalid}\ncron: '14/15 * * * * *'\nmetrics: [{id: power, type: input, format: int16, register: 65535}]").unwrap();
        for kind in ["modbus-tcp", "modbus-udp"] {
            let c = Cursor {
                file: std::path::Path::new("test"),
                path: "sources[0]".into(),
                node: &root,
            };
            let mut errors = Errors::default();
            let cfg = Modbus::decode(kind, c.fields(&mut errors).unwrap(), &mut errors);
            let cfg = errors.finish(cfg).unwrap().unwrap();
            assert_eq!(cfg.endpoint.port, 502);
            assert_eq!(cfg.unit, 0);
            assert_eq!(cfg.metrics[0].scale, 0);
        }
    }
}
