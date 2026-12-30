# 0003 — Distinguish series identity, observations and availability

The owner approved this model for the first broker core. The first operational target is solar MQTT data: two inverters may publish `power` on the same channel without being the same series. Keep the [configuration contract](0001-migration.md); the terms below describe internal data, not a new YAML syntax.

[ADR 0010](0010-decimal-values.md) supersedes the original numeric variants and standard-library-only constraint below; series identity and availability are unchanged.

## Decision

- `MetricKey` is `(SourceId, MetricName, Labels)`. Source and name are distinct string types, never a concatenated key. Keep dots and spelling verbatim. `Labels` is a `BTreeMap<String, String>`: label names are unique, insertion order does not affect equality or hashing, and `01` is distinct from `1`. An unlabeled series has an empty map. A future decoder must detect duplicate label declarations before constructing a map; a map alone cannot report overwritten values.
- `Measurement` holds a key, a numeric `Value`, an optional unit string and an absolute `timestamp` (`SystemTime`). Only the key determines series identity. A unit change is not a conversion. Preserve `Integer(i64)`, `Unsigned(u64)` and `Float(f64)` as distinct variants. Converting everything to floating point would lose large counter values. Do not encode missing or invalid observations as zero or NaN. A decoder error is not a measurement.
- `MeasurementBatch` groups one acquisition, not one HTTP request. Keep every observation in order, even repeated keys, in a `Vec`. One monotonic `received_at` (`Instant`) is supplied by the caller. Each observation may have a different device time; use reception wall time if the device supplies none. Interpret absolute times on the UTC timeline. Neither clock is read by this model. Never persist an `Instant` or use device time for elapsed-time checks.
- `MetricState` describes availability separately: `Available(Measurement)`, `Stale(Measurement)` or `Unavailable`. Stale retains the original observation; unavailable has no numeric payload. A future registry must retain the key and receipt instant separately when it needs them. No expiry policy here.

## Boundaries and verification

Use one standard-library-only module in the application, not the config library. The ordered map prioritizes predictable identity over optimizing lookup before profiling. No unit algebra, time parser, output label policy, dynamic routing, registry, queue, scheduler or I/O. Transport batching remains independent of acquisition boundaries.

Tests must use equal keys with different label insertion orders in a hash collection, distinguish devices and channels, exercise unlabeled dotted names, preserve integer extremes and fractional values, separate the two clocks, and distinguish real zero, stale and unavailable. Verify with `./check`.
