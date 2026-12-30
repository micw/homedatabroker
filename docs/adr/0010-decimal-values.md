# 0010 — One bounded decimal measurement type

Owner-approved. Supersedes only the numeric representation and conversion rules in [0003](0003-measurement-model.md), [0007](0007-http-output.md), [0008](0008-mqtt-json.md) and [0009](0009-mqtt-sml.md). No YAML change, new output or aggregation engine.

## Decision

Use a private `bigdecimal` 0.4.11 value inside `measurement::Value` (MIT/Apache-2.0, pure Rust). Values compare numerically, not by signedness, scale or source format. They are cloned when projecting a measurement and borrowed when encoding it. The original acquisition and timestamps stay unchanged. `rust_decimal` was faster and smaller in local microbenchmarks, but its fixed coefficient and scale can round even checked arithmetic and exclude valid SML scales. A float/decimal enum would push promotion decisions into every consumer.

- RAW and numeric JSON fields use decimal text directly, including scientific notation. No binary intermediate, special float tokens, digit separators or fallback to float on overflow. Preserve fractional trailing zeros after exponent adjustment. This admits values beyond i64/u64 and the float range. JSON iteration still uses the existing fan-out bound.
- SML bare `$(VALUE)` uses its integer coefficient and signed power of ten directly. Even the full wire scale range fits. Keep the 64-bit **wire** limit, not a 64-bit cap on the scaled result. Text templates still see the decimal point and trailing zeros.
- For actual finite binary floats, use shortest round-trip decimal formatting at the original width, never widen f32 first. Normalize signed zero. This cannot undo previous device rounding. No other code constructs the inner decimal directly.
- Bound textual input to 256 bytes (therefore at most 256 coefficient digits) and the absolute effective scale (fractional digits minus exponent) to 1024 before plain formatting or arithmetic. Plain text then needs at most 1281 bytes including sign. These technical limits are independent of any destination. Charge a conservative fixed allowance for the bounded coefficient in addition to the queue's model slots. Not an RSS guarantee. Future arithmetic must enforce operand and result bounds and specify rounding for non-terminating division.
- Console prints bounded plain decimals. HTTP checks conversion to finite binary64, accepting ordinary rounding but rejecting overflow and nonzero values rounded to zero. Send the original decimal, not the converted float. There is no invalid sentinel in our historical import contract: skip only that sample, count it locally and rate-limit sanitized diagnostics per output. Never substitute zero. A future target may emit an explicit invalid marker only when its protocol defines one. HTTP acceptance still does not guarantee storage precision.

## Verification

Check decimal text, both float widths and extremes, SML scalers, long counters, malformed values, exponent boundaries, queue limits, routing and separate console/HTTP outcomes. Exercise `./check`, loopback MQTT and isolated VictoriaMetrics, including SML. No production data is needed.
