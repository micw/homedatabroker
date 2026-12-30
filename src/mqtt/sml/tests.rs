use super::*;
use sml_kit::{ListEntry, Obis, encode_frame, sim::Telegram};

const POWER: ListEntry<'static> = ListEntry::number(Obis::POWER, Unit::W, -2, -1230);

fn messages(entries: &[ListEntry<'_>]) -> Vec<u8> {
    let mut payload = vec![0; MAX_PACKET];
    let size = Telegram {
        server_id: b"\x0a\x01DZG\x01\0\0\0\x01",
        file_id: b"test",
        entries,
    }
    .write(&mut payload)
    .unwrap();
    payload.truncate(size);
    payload
}

fn frame(payload: &[u8]) -> Vec<u8> {
    let mut wire = vec![0; MAX_PACKET];
    let size = encode_frame(payload, &mut wire).unwrap();
    wire.truncate(size);
    wire
}

#[test]
fn signed_power_exact_counter_and_obis_fallback_in_wire_order() {
    let wire = frame(&messages(&[
        ListEntry::number(Obis([1, 0, 96, 1, 0, 255]), Unit::COUNT, 0, 42),
        POWER,
        ListEntry::bytes(Obis::POWER, b"not a number"),
        ListEntry::unsigned(Obis::ENERGY_IMPORT, Unit::WH, 0, u64::MAX),
        ListEntry {
            unit: None,
            scaler: None,
            obis: Obis([1, 2, 3, 4, 5, 6]),
            ..POWER
        },
    ]));
    let hex: String = wire.iter().map(|b| format!("{b:02X}")).collect();
    for result in [decode(&wire, false), decode(hex.as_bytes(), true)] {
        let rows = result.unwrap();
        let fields: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.name.as_str(),
                    r.obis.as_str(),
                    r.value.to_string(),
                    r.unit.as_str(),
                )
            })
            .collect();
        assert_eq!(
            fields,
            [
                ("powerTotal", "1-0:16.7.0*255", "-12.30".to_owned(), "WATT"),
                (
                    "energyImportTotal",
                    "1-0:1.8.0*255",
                    "18446744073709551615".to_owned(),
                    "WATT_HOUR"
                ),
                ("1-2:3.4.5*6", "1-2:3.4.5*6", "-1230".to_owned(), ""),
            ]
        );
    }
    for tail in ["f", "xy", "  "] {
        assert!(decode(format!("{hex}{tail}").as_bytes(), true).is_none());
    }
}

#[test]
fn subscription_defaults_preserve_units_order_and_binary_data() {
    use rumqttc::{Publish, QoS};
    let source = super::super::tests::config(
        r#"- topics: [meter/+]
  extract: SML
  metrics:
    - name: grid.$(SML:NAME)
      labels: {id: '$(TOPIC:2)', obis: '$(SML:OBIS)'}
    - name: copy
      unit: measured-$(UNIT)
- topics: [meter/+]
  metric: text.only
  value: 1"#,
    );
    let wire = frame(&messages(&[POWER, POWER]));
    assert!(std::str::from_utf8(&wire).is_err());
    let batch = source
        .acquisition("mqtt", &Publish::new("meter/01", QoS::AtLeastOnce, wire))
        .unwrap();
    let m = batch.measurements;
    assert_eq!(m.len(), 4);
    assert!(
        m.iter()
            .all(|r| r.timestamp == m[0].timestamp && r.value.to_string() == "-12.30")
    );
    assert_eq!(m[0].key.name.0, "grid.powerTotal");
    assert_eq!(m[1].unit.as_deref(), Some("WATT"));
    assert_eq!(m[1].key.labels["id"], "01");
    assert_eq!(m[1].key.labels["obis"], "1-0:16.7.0*255");
    assert_eq!(m[2].key.name.0, "copy");
    assert_eq!(m[3].unit.as_deref(), Some("measured-WATT"));
}

#[test]
fn fanout_limit_keeps_direct_siblings_and_never_partially_expands() {
    use rumqttc::{Publish, QoS};
    let mapping = "- topics: [meter]\n  extract: SML_HEX\n  metric: $(SML:NAME)\n";
    let hex: String = frame(&messages(&[POWER; 256]))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let publish = Publish::new("meter", QoS::AtMostOnce, hex);
    let source = super::super::tests::config(&mapping.repeat(2));
    assert_eq!(
        source
            .acquisition("mqtt", &publish)
            .unwrap()
            .measurements
            .len(),
        512
    );
    let mixed = super::super::tests::config(
        &(mapping.repeat(2) + "- topics: [meter]\n  metric: alive\n  value: 1"),
    );
    for packet in [publish, Publish::new("meter", QoS::AtMostOnce, "not hex")] {
        let m = mixed.acquisition("mqtt", &packet).unwrap().measurements;
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].key.name.0, "alive");
    }
}

#[test]
fn negative_scalers_preserve_integral_measurements_without_changing_label_text() {
    use crate::measurement::Value;
    use rumqttc::{Publish, QoS};
    let wire = frame(&messages(&[
        ListEntry::unsigned(Obis::ENERGY_IMPORT, Unit::WH, -1, 90_071_992_547_409_930),
        ListEntry::number(Obis::POWER, Unit::W, -2, -900_719_925_474_099_300),
        POWER,
    ]));
    let hex: String = wire.iter().map(|b| format!("{b:02x}")).collect();
    for (extract, data) in [("SML", wire), ("SML_HEX", hex.into_bytes())] {
        let c = super::super::tests::config(&format!(
            "- topics: [meter]\n  extract: {extract}\n  metric: $(SML:NAME)\n  labels: {{text: '$(VALUE)'}}"
        ));
        let entries = c
            .acquisition("s", &Publish::new("meter", QoS::AtMostOnce, data))
            .unwrap()
            .measurements;
        assert_eq!(entries[0].value, Value::from(9_007_199_254_740_993_i64));
        assert_eq!(entries[0].key.labels["text"], "9007199254740993.0");
        assert_eq!(entries[1].value, Value::from(-9_007_199_254_740_993_i64));
        assert_eq!(entries[1].key.labels["text"], "-9007199254740993.00");
        assert_eq!(entries[2].value, "-12.30".parse::<Value>().unwrap());
    }
}

#[test]
fn a_coincident_literal_or_topic_is_not_a_scaled_reading() {
    use crate::measurement::Value;
    use rumqttc::{Publish, QoS};
    let source = super::super::tests::config(
        r#"- topics: [meter/+]
  extract: SML
  metrics:
    - {name: constant, value: '1.0'}
    - {name: topic, value: '$(TOPIC:2)'}
    - {name: original, value: ' $(VALUE) ' }"#,
    );
    let wire = frame(&messages(&[
        ListEntry::number(Obis::POWER, Unit::W, -1, 10),
        POWER,
    ]));
    let m = source
        .acquisition("s", &Publish::new("meter/1.0", QoS::AtMostOnce, wire))
        .unwrap()
        .measurements;
    assert_eq!(m.len(), 6);
    assert!(m[..4].iter().all(|r| r.value.to_string() == "1.0"));
    assert_eq!(m[4].value.to_string(), "1.0");
    assert_eq!(m[5].value, "-12.30".parse::<Value>().unwrap());
}

#[test]
fn integer_scaling_never_wraps_or_rounds_an_overflow() {
    let wire = frame(&messages(&[
        ListEntry::unsigned(Obis::ENERGY_IMPORT, Unit::WH, 1, u64::MAX),
        ListEntry::number(Obis::POWER, Unit::W, 1, i64::MIN),
        ListEntry::number(Obis::POWER, Unit::W, 127, 1),
        ListEntry::number(Obis::POWER, Unit::W, 127, 0),
        ListEntry::number(Obis::POWER, Unit::W, 19, 1),
        ListEntry::number(Obis::POWER, Unit::W, -3, -1),
    ]));
    let rows = decode(&wire, false).unwrap();
    let values: Vec<_> = rows.iter().map(|r| r.value.to_string()).collect();
    assert_eq!(
        values,
        [
            "184467440737095516150".to_owned(),
            "-92233720368547758080".to_owned(),
            format!("1{}", "0".repeat(127)),
            "0".to_owned(),
            "10000000000000000000".to_owned(),
            "-0.001".to_owned()
        ]
    );
}

#[test]
fn only_first_frame_and_both_crc_layers_must_pass() {
    let mut payload = messages(&[POWER]);
    let wire = frame(&payload);
    assert_eq!(decode(&wire.repeat(2), false).unwrap().len(), 1);
    assert!(decode(&wire[..wire.len() - 1], false).is_none());
    let mut broken = wire.clone();
    *broken.last_mut().unwrap() ^= 1;
    broken.extend(wire);
    assert!(decode(&broken, false).is_none());

    // Corrupt the closing message's CRC after a valid reading, then reframe.
    let crc = payload.len() - 2;
    payload[crc] ^= 1;
    assert!(decode(&frame(&payload), false).is_none());
}

#[test]
fn bare_sensor_time_does_not_enable_lenient_crc() {
    use sml_kit::{Message, Reader, crc};

    let payload = messages(&[POWER]);
    let mut reader = Reader::new(&payload);
    Message::read(&mut reader, ParseOptions::default()).unwrap();
    let start = reader.position();
    Message::read(&mut reader, ParseOptions::default()).unwrap();
    // Strip the simulator's SML_Time choice wrapper, keeping the unsigned
    // seconds index. Recompute just the GetListResponse message CRC.
    let mut list = payload[start..reader.position() - 4].to_vec();
    let time = list.windows(3).position(|w| w == [0x72, 0x62, 1]).unwrap();
    list.drain(time..time + 3);
    let checksum = crc::x25(&list).to_le_bytes();
    list.extend([0x63, checksum[0], checksum[1], 0]);
    assert_eq!(decode(&frame(&list), false).unwrap().len(), 1);
    let end = list.len();
    list.swap(end - 3, end - 2);
    assert!(decode(&frame(&list), false).is_none());
}

#[test]
fn rejects_oversized_packets_and_entire_overfull_lists() {
    let mut wire = frame(&messages(&[POWER; 256]));
    wire.resize(MAX_PACKET, 0);
    assert_eq!(decode(&wire, false).unwrap().len(), 256);
    wire.push(0);
    assert!(decode(&wire, false).is_none());
    assert!(decode(&frame(&messages(&[POWER; 257])), false).is_none());
}

#[test]
fn java_unit_codes_distinguish_absent_count_and_unknown() {
    assert_eq!(unit_name(None), Some(""));
    assert_eq!(unit_name(Some(Unit(0))), Some("EMPTY"));
    assert_eq!(unit_name(Some(Unit::COUNT)), Some("COUNT"));
    assert_eq!(unit_name(Some(Unit(51))), None);
}

#[test]
fn java_meter_id_uses_low_nibble_and_signed_fixed_width_fields() {
    assert_eq!(
        meter_id(b"\x0a\x1aSIM\x67\0\0\0\x01").as_deref(),
        Some("ASIM0300000001")
    );
    assert_eq!(
        meter_id(b"\x09\x01SIM\xff\xff\xff\xff\xfe").as_deref(),
        Some("1SIM-01-00000002")
    );
    assert!(meter_id(b"short").is_none());
}
