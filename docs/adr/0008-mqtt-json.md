# 0008 — MQTT JSON socket meters and device time

Implementation proposal for the socket slice. Extend [the MQTT input](0006-mqtt.md), not the router or the HTTP worker. No parallel decoder configuration dialect, JSONPath engine or deployment change.

## Mapping

Use Java HDB `extract: JSON`, `$(JSON:KEY)` and `$(VALUE)` (default). One matching subscription visits numeric leaves of a JSON document in sorted dotted-key order, with one-based array positions and `VALUE` for a scalar root. Attribute strings that represent finite numbers are accepted; ignore booleans, nulls, invalid numbers and text. Keep integer precision and the existing [numeric model](0003-measurement-model.md). Use exact [output rules](0004-routing.md) to rename `ENERGY.Total`, `ENERGY.Power`, `ENERGY.Voltage` to `totalEnergy`, `power`, `voltage` for `steckdose/+/SENSOR`. Topic level 2 remains the meter string. Do not export every new firmware field.

`serde_json` (MIT/Apache-2.0, pure Rust) with borrowed `RawValue` preserves number tokens without rounding overflowing integers through f64. Build one flat index per matched packet, not per route. Nested containers are scanned again up to a bounded depth. Require standard JSON, not the Java parser's single-quote extension. Duplicate members use the last value; conflicting flattened paths invalidate the JSON mapping. Skip oversized scalar values. Bound nesting to 24 edges, dotted names to 256 bytes, scalar paths to 256, and total candidate measurements to 512 before expansion. Invalid JSON does not poison RAW mappings. Keep the existing packet, template and routing limits.

## Time

Java HDB does not use a device time. Preserve its receipt-time default. For JSON only, add optional `time: $(JSON:Time)` selecting a string by its flattened key before numeric filtering. This is a field selector, not an expression. Follow mqtt2openmetrics for socket ISO date-times: an explicit offset or Z wins, otherwise interpret local wall time in the system zone (container: Europe/Berlin). Use Jiff's compatible DST rule: earlier instant on overlap, shift forward by the gap. A missing, non-string or invalid time falls back to one wall-clock receipt instant per packet. Do not infer epoch units. Monotonic receipt time is unchanged; [HTTP](0007-http-output.md) still emits Unix seconds.

Verify with synthetic JSON, winter/summer and DST boundaries, malformed packets, sibling isolation, integer limits, legacy prefixes, fan-out limits and a loopback Mosquitto → HTTP test. Production cutover requires separate approval.
