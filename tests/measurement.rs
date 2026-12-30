use std::collections::HashSet;
use std::time::{Duration, Instant, UNIX_EPOCH};

use homedatabroker::measurement::*;

fn key(source: &str, name: &str, labels: &[(&str, &str)]) -> MetricKey {
    MetricKey {
        source: SourceId(source.into()),
        name: MetricName(name.into()),
        labels: labels.iter().map(|&(k, v)| (k.into(), v.into())).collect(),
    }
}

#[test]
fn series_lookup_uses_exact_source_name_and_unordered_labels() {
    let labels = [("channel", "01"), ("phase", "A")];
    let series = HashSet::from([key("East", "power", &labels)]);
    assert!(series.contains(&key("East", "power", &[labels[1], labels[0]])));
    assert!(!series.contains(&key("West", "power", &labels)));
    assert!(!series.contains(&key("East", "Power", &labels)));
    assert!(!series.contains(&key("East", "power", &[("channel", "1"), labels[1]])));
    assert!(!series.contains(&key("East", "power", &[("input", "01"), labels[1]])));
    assert!(!series.contains(&key("East", "power", &[])));
}

#[test]
fn dots_do_not_change_unlabeled_series_boundaries() {
    let power = key("roof.East", "ac.power", &[]);
    assert!(power.labels.is_empty());
    assert_eq!(power.source.0, "roof.East");
    assert_eq!(power.name.0, "ac.power");
    assert_ne!(power, key("roof", "East.ac.power", &[]));
}

#[test]
fn decimal_equality_preserves_precision_without_source_type_tags() {
    assert_ne!(Value::from(i64::MIN), Value::from(i64::MIN + 1));
    assert_ne!(Value::from(i64::MAX), Value::from(i64::MAX - 1));
    assert_ne!(Value::from(u64::MAX), Value::from(u64::MAX - 1));
    assert_ne!(Value::from_f32(0.5).unwrap(), Value::from(0_i64));
    assert_eq!(Value::from(1_i64), Value::from(1_u64));
    assert_eq!(Value::from(1_i64), "1.00".parse::<Value>().unwrap());
}

#[test]
fn decimal_equality_handles_carry_across_coefficient_limbs() {
    for sign in ["", "-"] {
        let n = format!("{sign}7922816251633193472");
        let a = n.parse::<Value>().unwrap();
        let b = format!("{n}.0000000000").parse::<Value>().unwrap();
        let c = format!("{n}.0000000001").parse::<Value>().unwrap();
        assert_eq!(a, b);
        assert_eq!(b, a);
        assert_ne!(a, c);
    }
}

#[test]
fn decimals_preserve_scale_and_large_counters_without_binary_rounding() {
    for (input, plain) in [
        ("+21.30", "21.30"),
        ("-0.00", "0.00"),
        ("0e3", "0"),
        (".25", "0.25"),
        (" 2. ", "2"),
        ("1.2500E+2", "125.00"),
        ("-1.2300e-2", "-0.012300"),
        ("18446744073709551616.01", "18446744073709551616.01"),
        (
            "0.12345678901234567890123456789",
            "0.12345678901234567890123456789",
        ),
    ] {
        let value = input.parse::<Value>().unwrap();
        assert_eq!(value.to_string(), plain);
        assert_eq!(value.as_f64_text().as_deref(), Some(plain));
    }
    assert_eq!(Value::from_scaled_integer(29, -1).to_string(), "2.9");
    assert_eq!(
        Value::from_scaled_integer(1, i8::MIN).to_string(),
        format!("0.{}1", "0".repeat(127))
    );
    assert_eq!(
        Value::from_scaled_integer(i128::MIN, i8::MAX).to_string(),
        format!("{}{}", i128::MIN, "0".repeat(127))
    );
}

#[test]
fn decimal_limits_are_independent_of_the_destination() {
    for bad in [
        "",
        " ",
        "e0",
        ".",
        "-.",
        ".-1",
        "1..1",
        "1_2",
        "--2",
        "1e",
        "0e+",
        "1e1e1",
        "1e-1.2",
        "NaN",
        "-inf",
        "1e-1025",
        "1.0e-1024",
        "1e1025",
        "0e-2147483648",
        "1e1000000000",
        "1e-9223372036854775808",
    ] {
        assert!(bad.parse::<Value>().is_err(), "{bad}");
    }
    let digits = "9".repeat(256);
    assert_eq!(digits.parse::<Value>().unwrap().to_string(), digits);
    assert!("9".repeat(257).parse::<Value>().is_err());
    for (text, expected) in [
        ("1e1024", format!("1{}", "0".repeat(1024))),
        ("1e-1024", format!("0.{}1", "0".repeat(1023))),
        ("1.0e1025", format!("1{}", "0".repeat(1025))),
    ] {
        let v = text.parse::<Value>().unwrap();
        assert_eq!(v.to_string(), expected);
        assert!(v.as_f64_text().is_none());
    }
    assert!("0e-1024".parse::<Value>().unwrap().as_f64_text().is_some());
}

#[test]
fn checked_sum_limits_terms_and_preserves_decimal_scale() {
    assert_eq!(Value::checked_sum([]).unwrap().to_string(), "0");
    let unit = "0.01".parse::<Value>().unwrap();
    assert_eq!(
        Value::checked_sum([&unit; 256]).unwrap().to_string(),
        "2.56"
    );
    assert!(Value::checked_sum([&unit; 257]).is_none());

    for (terms, expected) in [
        (["0.1", "0.2", "0.0000"], "0.3000"),
        (["-0.10", "-0.2", "0.300"], "0.000"),
        (
            ["-18446744073709551616.01", "1", "-0.090"],
            "-18446744073709551615.100",
        ),
    ] {
        let values = terms.map(|text| text.parse::<Value>().unwrap());
        assert_eq!(Value::checked_sum(&values).unwrap().to_string(), expected);
    }
}

#[test]
fn checked_sum_allows_cancellation_across_the_full_scale_gap() {
    let [large, small, negative] =
        ["1e1024", "-1e-1024", "-1e1024"].map(|s| s.parse::<Value>().unwrap());
    assert!(Value::checked_sum([&large, &small]).is_none());
    for terms in [
        [&large, &small, &negative],
        [&small, &negative, &large],
        [&large, &negative, &small],
    ] {
        assert_eq!(
            Value::checked_sum(terms).unwrap().to_string(),
            small.to_string()
        );
    }
}

#[test]
fn checked_sum_drops_only_the_zeros_needed_to_fit() {
    let nines = "9".repeat(256).parse::<Value>().unwrap();
    let one = Value::from(1_i64);
    assert!(Value::checked_sum([&nines, &one, &one]).is_none());
    assert_eq!(
        Value::checked_sum([&nines, &one]).unwrap().to_string(),
        format!("1{}", "0".repeat(256))
    );

    let integer = format!("-{}", "9".repeat(254)).parse::<Value>().unwrap();
    let zero = "0e-1024".parse::<Value>().unwrap();
    assert_eq!(
        Value::checked_sum([&zero, &integer]).unwrap().to_string(),
        format!("{integer}.00")
    );
}

#[test]
fn checked_sum_cannot_trade_coefficient_digits_for_excess_scale() {
    let mut value = format!("{}e1024", "9".repeat(250))
        .parse::<Value>()
        .unwrap();
    // Reach exactly 256 digits at scale -1024, beyond the text input limit.
    for _ in 0..6 {
        value = Value::checked_sum([&value; 10]).unwrap();
    }
    assert_eq!(
        value.to_string(),
        format!("{}{}", "9".repeat(250), "0".repeat(1030))
    );
    assert!(Value::checked_sum([&value; 10]).is_none());
}

#[test]
fn shortest_float_conversion_is_at_the_original_width() {
    assert_eq!(Value::from_f32(21.3).unwrap().to_string(), "21.3");
    assert_eq!(Value::from_f64(21.3).unwrap().to_string(), "21.3");
    assert_ne!(
        Value::from_f32(21.3).unwrap(),
        Value::from_f64(f64::from(21.3_f32)).unwrap()
    );
    for v in [
        f32::MIN,
        f32::MAX,
        f32::MIN_POSITIVE,
        f32::from_bits(1),
        -0.0,
        0.1,
    ] {
        assert_eq!(
            Value::from_f32(v)
                .unwrap()
                .to_string()
                .parse::<f32>()
                .unwrap(),
            v
        );
    }
    for v in [
        f64::MIN,
        f64::MAX,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        -0.0,
        0.1,
        0.1 + 0.2,
    ] {
        assert_eq!(
            Value::from_f64(v)
                .unwrap()
                .as_f64_text()
                .unwrap()
                .parse::<f64>()
                .unwrap(),
            v
        );
    }
    for v in [f64::INFINITY, f64::NEG_INFINITY, f64::NAN] {
        assert!(Value::from_f64(v).is_err());
        assert!(Value::from_f32(v as f32).is_err());
    }
}

#[test]
fn acquisition_keeps_repeated_series_in_input_order_not_device_time_order() {
    let first = Measurement {
        key: key("East", "power", &[]),
        value: Value::from(500_i64),
        unit: Some("W".into()),
        timestamp: UNIX_EPOCH + Duration::from_secs(10),
    };
    let second = Measurement {
        key: first.key.clone(),
        value: Value::from_f64(0.5).unwrap(),
        unit: Some("kW".into()),
        timestamp: UNIX_EPOCH,
    };
    let received_at = Instant::now();
    let batch = MeasurementBatch {
        received_at,
        measurements: vec![first.clone(), second.clone()],
    };
    assert_eq!(batch.received_at, received_at);
    assert_eq!(batch.measurements, [first, second]);
    assert_eq!(batch.measurements[0].key, batch.measurements[1].key);
}

#[test]
fn stale_retains_real_zero_and_is_not_unavailable() {
    let zero = Measurement {
        key: key("East", "power", &[]),
        value: Value::from(0_i64),
        unit: None,
        timestamp: UNIX_EPOCH,
    };
    let available = MetricState::Available(zero.clone());
    let stale = MetricState::Stale(zero.clone());
    assert_ne!(available, stale);
    assert_ne!(available, MetricState::Unavailable);
    assert_ne!(stale, MetricState::Unavailable);
    assert!(matches!(stale, MetricState::Stale(original) if original == zero));
}
