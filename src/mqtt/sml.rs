use super::MAX_PACKET;
use sml_kit::{Body, Decoder, Messages, ParseOptions, Quantity, Unit};

const MAX_READINGS: usize = 256;

pub(super) struct Reading {
    pub(super) name: String,
    pub(super) obis: String,
    pub(super) value: String,
    pub(super) unit: String,
}

pub(super) fn decode(payload: &[u8], hex: bool) -> Option<Vec<Reading>> {
    if payload.len() > MAX_PACKET {
        return None;
    }
    let bytes;
    let wire = if hex {
        // Validate the entire hex string, including anything after the first frame.
        bytes = unhex(payload)?;
        &bytes[..]
    } else {
        payload
    };
    let mut decoder = Decoder::new(vec![0; wire.len()]);
    for &byte in wire {
        if let Some(frame) = decoder.push(byte).ok()? {
            // Java's MessageExtractor takes one frame, not the last valid one.
            return readings(frame);
        }
    }
    None
}

fn unhex(payload: &[u8]) -> Option<Vec<u8>> {
    let (pairs, rest) = payload.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[hi, lo]| {
            let hi = char::from(hi).to_digit(16)?;
            let lo = char::from(lo).to_digit(16)?;
            Some((hi * 16 + lo) as u8)
        })
        .collect()
}

fn readings(frame: &[u8]) -> Option<Vec<Reading>> {
    // Some meters omit the time choice tag. Keep strict CRCs and the wire sign.
    let options = ParseOptions {
        bare_time: true,
        ..ParseOptions::default()
    };
    let mut result = Vec::new();
    for message in Messages::new(frame, options) {
        let Body::GetListResponse(list) = message.ok()?.body else {
            continue;
        };
        for entry in list.entries.iter() {
            let entry = entry.ok()?;
            let unit = unit_name(entry.unit)?;
            let Some(quantity) = entry.quantity() else {
                continue;
            };
            let obis = entry.obis.to_string();
            let Some(name) = reading_name(&obis) else {
                continue;
            };
            let Some(value) = decimal(quantity) else {
                continue;
            };
            if result.len() == MAX_READINGS {
                return None;
            }
            result.push(Reading {
                name: name.to_owned(),
                obis,
                value,
                unit: unit.to_owned(),
            });
        }
    }
    Some(result)
}

fn decimal(mut quantity: Quantity) -> Option<String> {
    if quantity.exponent <= 0 {
        // Display inserts the decimal point without going through a float.
        quantity.unit = None;
        return Some(quantity.to_string());
    }
    // A positive scaler still denotes an integer. Don't round an overflow via
    // scientific notation, even if a template would append a decimal point.
    if quantity.mantissa == 0 {
        return Some("0".into());
    }
    let integer = quantity.to_scale(0)?;
    (i128::from(i64::MIN)..=i128::from(u64::MAX))
        .contains(&integer)
        .then(|| integer.to_string())
}

// Java SMLDecoder metadata exclusions and ObisNameMap, including the MQTT fallback.
fn reading_name(obis: &str) -> Option<&str> {
    Some(match obis {
        "129-129:199.130.3*255"
        | "1-0:0.0.9*255"
        | "1-0:0.0.0*255"
        | "1-0:96.1.0*255"
        | "1-0:96.5.0*255"
        | "1-0:96.50.1*1"
        | "1-0:96.50.1*4"
        | "1-0:96.50.4*4"
        | "1-0:96.90.2*1"
        | "1-0:96.90.2*2"
        | "1-0:0.2.0*0"
        | "1-0:0.2.0*1"
        | "1-0:97.97.0*0"
        | "129-129:199.130.5*255" => return None,
        "1-0:1.8.0*255" => "energyImportTotal",
        "1-0:1.8.1*255" => "energyImportTariff1",
        "1-0:1.8.2*255" => "energyImportTariff2",
        "1-0:2.8.0*255" => "energyExportTotal",
        "1-0:2.8.1*255" => "energyExportTariff1",
        "1-0:2.8.2*255" => "energyExportTariff2",
        "1-0:16.7.0*255" => "powerTotal",
        "1-0:36.7.0*255" => "powerL1",
        "1-0:56.7.0*255" => "powerL2",
        "1-0:76.7.0*255" => "powerL3",
        "1-0:32.7.0*255" => "voltageL1",
        "1-0:52.7.0*255" => "voltageL2",
        "1-0:72.7.0*255" => "voltageL3",
        "1-0:31.7.0*255" => "currentL1",
        "1-0:51.7.0*255" => "currentL2",
        "1-0:71.7.0*255" => "currentL3",
        "1-0:81.7.1*255" => "phaseAngleUL2toUL1",
        "1-0:81.7.2*255" => "phaseAngleUL3toUL1",
        "1-0:81.7.4*255" => "phaseAngleIL1toUL1",
        "1-0:81.7.15*255" => "phaseAngleIL2toUL2",
        "1-0:81.7.26*255" => "phaseAngleIL3toUL3",
        "1-0:14.7.0*255" => "networkFrequency",
        _ => obis,
    })
}

// jSML EUnit.from(id).toString(), not sml-kit's display symbols. An absent
// unit differs from both EMPTY and COUNT. Unassigned codes fail in Java.
fn unit_name(unit: Option<Unit>) -> Option<&'static str> {
    let Some(Unit(code)) = unit else {
        return Some("");
    };
    Some(match code {
        0 => "EMPTY",
        1 => "YEAR",
        2 => "MONTH",
        3 => "WEEK",
        4 => "DAY",
        5 => "HOUR",
        6 => "MIN",
        7 => "SECOND",
        8 => "DEGREE",
        9 => "DEGREE_CELSIUS",
        10 => "CURRENCY",
        11 => "METRE",
        12 => "METRE_PER_SECOND",
        13 => "CUBIC_METRE",
        14 => "CUBIC_METRE_CORRECTED",
        15 => "CUBIC_METRE_PER_HOUR",
        16 => "CUBIC_METRE_PER_HOUR_CORRECTED",
        17 => "CUBIC_METRE_PER_DAY",
        18 => "CUBIC_METRE_PER_DAY_CORRECTED",
        19 => "LITRE",
        20 => "KILOGRAM",
        21 => "NEWTON",
        22 => "NEWTONMETER",
        23 => "PASCAL",
        24 => "BAR",
        25 => "JOULE",
        26 => "JOULE_PER_HOUR",
        27 => "WATT",
        28 => "VOLT_AMPERE",
        29 => "VAR",
        30 => "WATT_HOUR",
        31 => "VOLT_AMPERE_HOUR",
        32 => "VAR_HOUR",
        33 => "AMPERE",
        34 => "COULOMB",
        35 => "VOLT",
        36 => "VOLT_PER_METRE",
        37 => "FARAD",
        38 => "OHM",
        39 => "OHM_METRE",
        40 => "WEBER",
        41 => "TESLA",
        42 => "AMPERE_PER_METRE",
        43 => "HENRY",
        44 => "HERTZ",
        45 => "ACTIVE_ENERGY_METER_CONSTANT_OR_PULSE_VALUE",
        46 => "REACTIVE_ENERGY_METER_CONSTANT_OR_PULSE_VALUE",
        47 => "APPARENT_ENERGY_METER_CONSTANT_OR_PULSE_VALUE",
        48 => "VOLT_SQUARED_HOURS",
        49 => "AMPERE_SQUARED_HOURS",
        50 => "KILOGRAM_PER_SECOND",
        52 => "KELVIN",
        53 => "VOLT_SQUARED_HOUR_METER_CONSTANT_OR_PULSE_VALUE",
        54 => "AMPERE_SQUARED_HOUR_METER_CONSTANT_OR_PULSE_VALUE",
        55 => "METER_CONSTANT_OR_PULSE_VALUE",
        56 => "PERCENTAGE",
        57 => "AMPERE_HOUR",
        60 => "ENERGY_PER_VOLUME",
        61 => "CALORIFIC_VALUE",
        62 => "MOLE_PERCENT",
        63 => "MASS_DENSITY",
        64 => "PASCAL_SECOND",
        253 => "RESERVED",
        254 => "OTHER_UNIT",
        255 => "COUNT",
        _ => return None,
    })
}

// Decoder parity only: MQTT does not expose a server identifier. Java's
// NumberFormat retains the sign but clips digits to the specified width.
#[cfg(test)]
pub(super) fn meter_id(raw: &[u8]) -> Option<String> {
    fn digits(value: i32, width: usize) -> String {
        let sign = if value < 0 { "-" } else { "" };
        let n = value.unsigned_abs() % 10_u32.pow(width as u32);
        format!("{sign}{n:0width$}")
    }
    let [_, media, a, b, c, version, s1, s2, s3, s4, ..] = *raw else {
        return None;
    };
    let mut id = format!("{:X}", media & 15);
    for byte in [a, b, c] {
        id.push(char::from_u32(u32::from(byte as i8 as u16))?);
    }
    id.push_str(&digits(i32::from(version as i8), 2));
    id.push_str(&digits(i32::from_be_bytes([s1, s2, s3, s4]), 8));
    Some(id)
}

#[cfg(test)]
mod tests;
