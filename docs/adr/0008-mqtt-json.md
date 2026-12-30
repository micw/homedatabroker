# 0008 — MQTT JSON socket meters and device time

Extended by the owner-approved single/list mapping model. Extend [the MQTT input](0006-mqtt.md), not the router or the HTTP worker. No parallel decoder configuration dialect, JSONPath engine or deployment change.

[ADR 0010](0010-decimal-values.md) now defines numeric eligibility, including bounded decimals outside the binary64 range.

## Mapping

HomeDataBroker is the configuration contract, not mqtt2openmetrics. Normalize either `metric` with optional `value` or a nonempty `metrics` list of `name` and optional `value` at bind time. Reject combining the forms or a subscription `value` alongside the list. Each entry defaults to `$(VALUE)`. Inherit subscription `unit`, `time` and `labels`; a metric can replace the first two and override/add labels by key. Limit the result to 16 labels per metric and 256 mappings per source, independent of the 32-subscription/64-filter limits. No `tags` alias, mode flag or general expression language.

- RAW evaluates once per mapping. `$(PAYLOAD)` means the original UTF-8 payload, `$(VALUE)` the same RAW text. `$(UNIT)` contributes empty text for both supported extractors.
- JSON templates may read individual fields with `$(JSON:ENERGY.Power)` or `$(JSON:$.KEY)` for the literal field KEY. Direct mappings evaluate once per valid packet, even when unrelated numbers are present. Missing, null or oversized field dependencies skip that observation, not its siblings. Time fallback is separate.
- An effective name, value, unit or label using `$(KEY)` or `$(VALUE)` iterates over numeric leaves, even when mixed with direct fields. Keep `$(JSON:KEY)` as a deprecated Java HDB alias for `$(KEY)` in templates and warn once per source. For Java compatibility, literal/topic-only JSON templates without a direct field or payload also retain per-leaf repetition. No automatic exclusion of time or label fields. Expand in mapping order, then sorted dotted-key order, with one-based array positions and `VALUE` for a scalar root. Accept finite numeric strings; ignore booleans, nulls, invalid numbers and text during iteration. Preserve the [numeric model](0003-measurement-model.md).
- The [socket example](../../tests/fixtures/sockets.yaml) selects only three fields. Use exact [output rules](0004-routing.md) to expose `totalEnergy`, `power`, `voltage` for `steckdose/+/SENSOR`. Topic level 2 remains the meter string.

`serde_json` (MIT/Apache-2.0, pure Rust) with borrowed `RawValue` preserves number tokens without rounding overflowing integers through f64. Build one flat index per matched packet, not per route. Nested containers are scanned again up to a bounded depth. Require standard JSON, not the Java parser's single-quote extension. Duplicate members use the last value; conflicting flattened paths invalidate the JSON mapping. Skip oversized scalar values. Bound nesting to 24 edges, dotted names to 256 bytes, scalar paths to 256, and total candidate measurements to 512 before expansion. Invalid JSON does not poison RAW mappings. Keep the existing packet, template and routing limits.

## Time

Java HDB does not use a device time. Preserve its receipt-time default. For JSON only, add optional `time: $(JSON:Time)` selecting a string by its flattened key before numeric filtering. This is a field selector, not an expression. An optional `$.` prefix always addresses the root of the flattened document, including in time selectors. For extended ISO date-times (`YYYY-MM-DDTHH:MM[:SS[.fraction]]`), an explicit offset (whole seconds, up to ±18 hours) or Z wins, otherwise interpret local wall time in the system zone (container: Europe/Berlin). Treat second 60 as invalid rather than silently clamping it. Use Jiff's compatible DST rule: earlier instant on overlap, shift forward by the gap. A missing, non-string or invalid time falls back to one wall-clock receipt instant per packet. Do not infer epoch units. Monotonic receipt time is unchanged; [HTTP](0007-http-output.md) still emits Unix seconds.

Verify with synthetic JSON, winter/summer and DST boundaries, malformed packets, sibling isolation, integer limits, legacy prefixes, fan-out limits and a loopback Mosquitto → HTTP test. Production cutover requires separate approval.
