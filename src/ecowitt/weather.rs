//! Ecowitt custom uploads (imperial). Metric factors and weather formulas follow
//! ecowitt2mqtt c1a78a90 / meteocalc 1.1.0.
use super::UnitSystem;
use crate::measurement::Value;
use bigdecimal::{BigDecimal, RoundingMode, ToPrimitive};
use std::collections::BTreeMap;

type Reading = (&'static str, Value, &'static str);

impl UnitSystem {
    pub(super) fn unit(self, name: &str) -> Option<&'static str> {
        let metric = self == Self::Metric;
        Some(match name {
            "temp" | "tempin" | "feelslike" | "dewpoint" => {
                if metric {
                    "°C"
                } else {
                    "°F"
                }
            }
            "baromabs" | "baromrel" => {
                if metric {
                    "hPa"
                } else {
                    "inHg"
                }
            }
            "windspeed" | "windgust" | "maxdailygust" => {
                if metric {
                    "km/h"
                } else {
                    "mph"
                }
            }
            "rainrate" => {
                if metric {
                    "mm/h"
                } else {
                    "in/h"
                }
            }
            "eventrain" | "hourlyrain" | "dailyrain" | "weeklyrain" | "monthlyrain"
            | "yearlyrain" | "totalrain" => {
                if metric {
                    "mm"
                } else {
                    "in"
                }
            }
            "humidity" | "humidityin" => "%",
            "winddir" => "°",
            "solarradiation" => "W/m²",
            "uv" | "wh65batt" => "1",
            _ => return None,
        })
    }
}

pub(super) fn decode(fields: &BTreeMap<String, String>, units: UnitSystem) -> Vec<Reading> {
    let metric = units == UnitSystem::Metric;
    // Plain station decimals only. Bound the coefficient and scale before any
    // arithmetic, and use Value's grammar (BigDecimal also accepts separators).
    let read = |key: &str, min: i32, max: i32| {
        let text = fields.get(key)?;
        if text.len() > 32 || text.contains(['e', 'E']) {
            return None;
        }
        text.parse::<Value>().ok()?;
        let number = text.trim().parse::<BigDecimal>().ok()?;
        (number >= min && number <= max).then_some(number)
    };
    let mut readings = Vec::new();
    let mut push = |name, number: BigDecimal| {
        if let Some(unit) = units.unit(name)
            && let Ok(value) = number.to_plain_string().parse()
        {
            readings.push((name, value, unit));
        }
    };
    let temperature = |f: &BigDecimal| if metric { celsius(f) } else { f.clone() };

    let temp = read("tempf", -148, 176);
    let humidity = read("humidity", 0, 100);
    let speed = read("windspeedmph", 0, 300);
    if let Some(f) = &temp {
        push("temp", temperature(f));
    }
    if let Some(f) = read("tempinf", -148, 176) {
        push("tempin", temperature(&f));
    }
    if let Some(h) = &humidity {
        push("humidity", h.clone());
    }
    for (name, max) in [
        ("humidityin", 100),
        ("winddir", 360),
        ("solarradiation", 3000),
        ("uv", 50),
    ] {
        if let Some(n) = read(name, 0, max) {
            push(name, n);
        }
    }
    if let Some(n) = read("wh65batt", 0, 1).filter(|n| n.is_integer()) {
        push("wh65batt", n);
    }
    for (key, name) in [("baromrelin", "baromrel"), ("baromabsin", "baromabs")] {
        if let Some(inhg) = read(key, 5, 40) {
            push(
                name,
                if metric {
                    (inhg * BigDecimal::new(3_386_388_640_341_i64.into(), 11)).normalized()
                } else {
                    inhg
                },
            );
        }
    }
    let daily = read("maxdailygustmph", 0, 300).or_else(|| read("maxdailygust", 0, 300));
    for (name, mph) in [
        ("windspeed", speed.clone()),
        ("windgust", read("windgustmph", 0, 300)),
        ("maxdailygust", daily),
    ] {
        if let Some(mph) = mph {
            push(
                name,
                if metric {
                    (mph * BigDecimal::new(1_609_344.into(), 6)).normalized()
                } else {
                    mph
                },
            );
        }
    }
    for (key, name) in [
        ("rainratein", "rainrate"),
        ("eventrainin", "eventrain"),
        ("hourlyrainin", "hourlyrain"),
        ("dailyrainin", "dailyrain"),
        ("weeklyrainin", "weeklyrain"),
        ("monthlyrainin", "monthlyrain"),
        ("yearlyrainin", "yearlyrain"),
        ("totalrainin", "totalrain"),
    ] {
        let rate = key == "rainratein";
        if let Some(inches) = read(key, 0, if rate { 100 } else { 100_000 }) {
            push(
                name,
                if metric {
                    (inches * BigDecimal::new(254.into(), 1)).normalized()
                } else {
                    inches
                },
            );
        }
    }

    // Derived fields never use rounded metric observations or default missing
    // weather to zero. The nonlinear formulas need binary64, not the raw fields.
    if let (Some(f), Some(h)) = (temp, humidity)
        && let (Some(t), Some(rh)) = (f.to_f64(), h.to_f64())
    {
        if rh >= 1.0 {
            let dew = dew_point((t - 32.0) / 1.8, rh);
            let value = if metric { dew } else { dew * 1.8 + 32.0 };
            if let Some(n) = derived(value) {
                push("dewpoint", n);
            }
        }
        if let Some(mph) = speed.and_then(|v| v.to_f64()) {
            let feels = feels_like(t, rh, mph);
            let value = if metric { (feels - 32.0) / 1.8 } else { feels };
            if let Some(n) = derived(value) {
                push("feelslike", n);
            }
        }
    }
    readings
}

// Round only temperatures, to 12 fractional places, ties to even. Discard
// insignificant zeros on conversions but retain the scale of raw observations.
fn celsius(f: &BigDecimal) -> BigDecimal {
    ((f - 32_i32) * 5_i32 / 9_i32)
        .with_scale_round(12, RoundingMode::HalfEven)
        .normalized()
}

fn derived(value: f64) -> Option<BigDecimal> {
    format!("{value:.12}")
        .parse::<BigDecimal>()
        .ok()
        .map(|n| n.normalized())
}

fn dew_point(c: f64, rh: f64) -> f64 {
    let (b, k) = if c > 0.0 {
        (17.368, 238.88)
    } else {
        (17.966, 247.15)
    };
    let log_pressure = (rh / 100.0 * (b * c / (k + c)).exp()).ln();
    k * log_pressure / (b - log_pressure)
}

fn feels_like(t: f64, h: f64, mph: f64) -> f64 {
    if t <= 50.0 && mph > 3.0 {
        let wind = mph.powf(0.16);
        return 35.74 + 0.6215 * t - 35.75 * wind + 0.4275 * t * wind;
    }
    if t < 80.0 {
        return t;
    }
    let heat = 0.5 * (t + 61.0 + (t - 68.0) * 1.2 + h * 0.094);
    if heat < 80.0 {
        return heat;
    }
    // Rothfusz regression, without any further humidity adjustments.
    -42.379 + 2.04901523 * t + 10.14333127 * h
        - 0.22475541 * t * h
        - 0.00683783 * t.powi(2)
        - 0.05481717 * h.powi(2)
        + 0.00122874 * t.powi(2) * h
        + 0.00085282 * t * h.powi(2)
        - 0.00000199 * t.powi(2) * h.powi(2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(input: &[(&str, &str)]) -> BTreeMap<&'static str, String> {
        in_units(input, UnitSystem::Metric)
    }

    fn in_units(input: &[(&str, &str)], units: UnitSystem) -> BTreeMap<&'static str, String> {
        let fields = input
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.to_owned()))
            .collect();
        let mut result = BTreeMap::new();
        for (name, value, unit) in decode(&fields, units) {
            assert!(result.insert(name, format!("{value} {unit}")).is_none());
        }
        result
    }

    #[test]
    fn station_units_and_gust_aliases() {
        let out = samples(&[
            ("tempf", "33"),
            ("tempinf", "68"),
            ("humidityin", "51"),
            ("baromrelin", "29.92"),
            ("baromabsin", "30.01"),
            ("windspeedmph", "10"),
            ("windgustmph", "12.5"),
            ("maxdailygust", "20"),
            ("winddir", "360"),
            ("solarradiation", "475.210"),
            ("uv", "6"),
            ("wh65batt", "0"),
        ]);
        assert_eq!(out.len(), 12);
        assert_eq!(out["temp"], "0.555555555556 °C");
        assert_eq!(out["tempin"], "20 °C");
        assert_eq!(out["humidityin"], "51 %");
        assert_eq!(out["baromrel"], "1013.2074811900272 hPa");
        assert_eq!(out["baromabs"], "1016.2552309663341 hPa");
        assert_eq!(out["windspeed"], "16.09344 km/h");
        assert_eq!(out["windgust"], "20.1168 km/h");
        assert_eq!(out["maxdailygust"], "32.18688 km/h");
        assert_eq!(out["winddir"], "360 °");
        assert_eq!(out["solarradiation"], "475.210 W/m²");
        assert_eq!(out["uv"], "6 1");
        assert_eq!(out["wh65batt"], "0 1");
        let both = samples(&[("maxdailygust", "5"), ("maxdailygustmph", "10")]);
        assert_eq!(both["maxdailygust"], "16.09344 km/h");
    }

    #[test]
    fn rain_has_one_stable_name_in_both_systems() {
        for name in [
            "rainrate",
            "eventrain",
            "hourlyrain",
            "dailyrain",
            "weeklyrain",
            "monthlyrain",
            "yearlyrain",
            "totalrain",
        ] {
            let key = format!("{name}in");
            let out = samples(&[(&key, "0.010")]);
            let suffix = if name == "rainrate" { "/h" } else { "" };
            let imperial = in_units(&[(&key, "0.010")], UnitSystem::Imperial);
            assert_eq!(out.len(), 1);
            assert_eq!(imperial.len(), 1);
            assert_eq!(out[name], format!("0.254 mm{suffix}"));
            assert_eq!(imperial[name], format!("0.010 in{suffix}"));
        }
    }

    #[test]
    fn imperial_output_preserves_input_scale_and_converts_derived_values() {
        let input = [
            ("tempf", "68.00"),
            ("tempinf", "50"),
            ("humidity", "100"),
            ("baromrelin", "29.92"),
            ("windspeedmph", "5"),
            ("windgustmph", "12"),
            ("maxdailygust", "20"),
            ("solarradiation", "400"),
        ];
        let out = in_units(&input, UnitSystem::Imperial);
        assert!(out.keys().eq(samples(&input).keys()));
        assert_eq!(out["temp"], "68.00 °F");
        assert_eq!(out["tempin"], "50 °F");
        assert_eq!(out["feelslike"], "68 °F");
        assert_eq!(out["dewpoint"], "68 °F");
        assert_eq!(out["baromrel"], "29.92 inHg");
        assert_eq!(out["humidity"], "100 %");
        assert_eq!(out["windspeed"], "5 mph");
        assert_eq!(out["windgust"], "12 mph");
        assert_eq!(out["maxdailygust"], "20 mph");
        assert_eq!(out["solarradiation"], "400 W/m²");
    }

    #[test]
    fn meteocalc_thresholds_and_both_dew_point_ranges() {
        for (t, h, w, feels, dew) in [
            ("14", "80", "6", "-15.114432076927", "-12.793015594134"),
            ("50", "70", "3", "10", "4.786506508458"),
            ("50", "70", "10", "7.798224053071", "4.786506508458"),
            ("68", "50", "5", "20", "9.26742023785"),
            ("80", "20", "7", "25.911111111111", "1.866973008266"),
            ("90", "70", "5", "41.067789222222", "26.047698757174"),
        ] {
            let out = samples(&[("tempf", t), ("humidity", h), ("windspeedmph", w)]);
            assert_eq!(out["feelslike"], format!("{feels} °C"));
            assert_eq!(out["dewpoint"], format!("{dew} °C"));
        }
    }

    #[test]
    fn reject_invalid_fields_without_leaking_metadata_or_synthesizing_missing_samples() {
        let out = samples(&[
            ("PASSKEY", "42"),
            ("stationtype", "1"),
            ("unknown", "50"),
            ("tempf", "32"),
            ("humidity", "0"),
            ("humidityin", "101"),
            ("windspeedmph", "-1"),
            ("windgustmph", "NaN"),
            ("winddir", "361"),
            ("baromrelin", "1e999999999"),
            ("rainratein", "-0.1"),
            ("uv", "inf"),
            ("wh65batt", "0.5"),
            ("solarradiation", "1_2"),
            ("dewpoint", "42"),
            ("feelslike", "42"),
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out["temp"], "0 °C");
        assert_eq!(out["humidity"], "0 %");
        let calm = samples(&[("tempf", "32"), ("humidity", "100")]);
        assert_eq!(calm["dewpoint"], "0 °C");
        assert!(!calm.contains_key("feelslike"));
    }
}
