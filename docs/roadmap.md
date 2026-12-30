# Rust migration

1. Local bootstrap, review process, coding rules and [compatibility contract](adr/0001-migration.md).
2. [Declarative configuration design and acceptance criteria](adr/0002-config.md).
3. Offline validation of a small real subset: dummy source and console output, with diagnostic and compatibility tests.
4. [Measurement model](adr/0003-measurement-model.md) and [deterministic routing](adr/0004-routing.md).
5. [Runtime](adr/0005-runtime.md), [MQTT RAW](adr/0006-mqtt.md) → labeled solar measurements → [HTTP(S) import](adr/0007-http-output.md). Complete the [isolated daylight comparison](development/shadow.md) before owner-approved cutover.
6. [Socket-meter JSON and device time](adr/0008-mqtt-json.md), then heating mappings. Compare output series before retiring mqtt2openmetrics; migrate its configuration once, not its syntax. Gas meter excluded from this target.
7. [Binary and hexadecimal SML over MQTT](adr/0009-mqtt-sml.md). Validate against the Java decoder and an isolated importer before a separate meter cutover.
8. [Bounded decimal measurements](adr/0010-decimal-values.md) across sources, routing, queues and outputs. Preserve the decimal text sent to HTTP; verify storage separately.

## Proposed next slices (not yet implemented)

1. **Operational metrics.** Expose existing bounded queue and delivery counters, age, retries, invalid samples and source connectivity without exposing payloads, identifiers from topics or credentials. Verify under overload and disconnection; keep liveness and readiness independent of remote failures.
2. **Modbus input.** Confirm the required framing (Modbus TCP vs RTU over TCP), polling schedules and shared-connection semantics before selecting a library. Start with read-only input registers, signed/unsigned 16/32-bit vectors, byte order and exact decimal scaling. Verify timeouts, reconnects and partial reads against a synthetic loopback peer only.
3. **Scheduled sums.** Define bounded last-value state for explicitly selected inputs. Resolve label ambiguities, expiry clock, cycles, and missing versus zero before implementing `inputMetrics`, `requireAllInputs`, `expireInputsAfter` and decimal `sum`. Verify stale and missing inputs, clock boundaries and arithmetic limits without binary floats.
4. **MQTT publishing.** Define topic mapping, QoS, retention, invalid values, reconnect and acknowledgement behavior before implementing. Test decimal payloads, independent queue pressure, retry and shutdown with loopback subscribers.
5. **Cutover gate.** Compare required series, labels, units, timestamps and published topics against isolated reference outputs. Confirm separately whether any other Java adapters are required. Obtain explicit approval, establish rollback and keep a single writer per production series or topic.

These are planning proposals, not deployment or release authorization. No automatic migration or persistent delivery guarantee.
