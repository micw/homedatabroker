# 0009 — Decode SML meter readings inside the MQTT source

[ADR 0010](0010-decimal-values.md) supersedes the original scaled-result limits below. The wire coefficient remains limited to 64 bits.

Owner-approved extension of [MQTT ingestion](0006-mqtt.md) and [mapping](0008-mqtt-json.md). No serial reader, device access or change to the routing/HTTP contract.

Use `sml-kit` exactly 0.1.2, no default features (MIT OR Apache-2.0, pure Rust, no runtime dependencies). Keep the parser behind a small adapter. `sml-rs` also passed the active Java frame tests but needs more quantity conversion code. Do not copy the Java tokenizer or bring in a C library. Re-run the compatibility checks before changing this young dependency.

- `SML` receives binary transport frames, `SML_HEX` the same bytes as strict contiguous case-insensitive hexadecimal. Check the entire hex string before decoding. Use only the first frame like Java, not subsequent frames in the same capture. Reject transport errors and malformed messages; do not emit partial data before the whole frame passes. Require both transport and message CRCs (stricter than Java's inner check). Allow bare time in HYL packets; do not enable lenient CRCs or DZG sign correction.
- Emit numeric list entries in wire order for each mapping, including repeated keys. Preserve the Java metadata exclusions, 22 names, OBIS fallback and jSML unit names. `$(SML:NAME)`, `$(SML:OBIS)`, `$(VALUE)` and `$(UNIT)` are per reading. Do not publish device identifiers implicitly. Use the packet receipt time, not an SML seconds index. Do not substitute binary payloads into text templates.
- Decimal scaling uses integer mantissa and exponent before conversion to the [measurement model](0003-measurement-model.md). Preserve integers through i64/u64, not arbitrary 72-bit Java tokenizer inputs. Reject unrepresentable integers, not modulo truncation. Fractional observations use finite f64 in the broker. Keep the 64 KiB MQTT packet budget; reject a frame over 256 readings. Bound all iterating mappings together before allocating more than 512 candidates; preserve independent direct mappings.

Verification: synthetic frames and local Mosquitto → HTTP tests for both encodings, aliases, negative power, unsigned counters, malformed data, CRCs, ordering and recovery. Independently compare both adapter paths to the 14 positive and 3 negative active Java reference fixtures at `3ad8944`, without storing meter captures in the Rust checkout. No runtime or CI dependency on a second worktree.
