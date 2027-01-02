# Rust migration

1. Local bootstrap, review process, coding rules and [compatibility contract](adr/0001-migration.md).
2. [Declarative configuration design and acceptance criteria](adr/0002-config.md).
3. Offline validation of a small real subset: dummy source and console output, with diagnostic and compatibility tests.
4. [Measurement model](adr/0003-measurement-model.md) and [deterministic routing](adr/0004-routing.md).
5. [Runtime](adr/0005-runtime.md), [MQTT RAW](adr/0006-mqtt.md) → labeled solar measurements → [HTTP(S) import](adr/0007-http-output.md). Complete the [isolated daylight comparison](development/shadow.md) before owner-approved cutover.
6. [Socket-meter JSON and device time](adr/0008-mqtt-json.md), then heating mappings. Compare output series before retiring mqtt2openmetrics; migrate its configuration once, not its syntax. Gas meter excluded from this target.
7. [Binary and hexadecimal SML over MQTT](adr/0009-mqtt-sml.md). Validate against the Java decoder and an isolated importer before a separate meter cutover.
8. [Bounded decimal measurements](adr/0010-decimal-values.md) across sources, routing, queues and outputs. Preserve the decimal text sent to HTTP; verify storage separately.
9. [Operational metrics](adr/0011-operational-metrics.md) on the optional probe listener. Verify queue age, losses, retries, invalid samples and source connectivity under overload and disconnection, independently of local readiness.
10. [Read-only Modbus IP](adr/0012-modbus-input.md) with shared TCP and UDP endpoints, offset schedules and exact integer scaling. M5 is complete with one FC04 query per metric.
11. [Scheduled sums](adr/0013-scheduled-sums.md) with bounded input state, per-consumer expiry, exact decimal arithmetic and chained availability.
12. [Latest-only MQTT publishing](adr/0014-mqtt-output.md) with one fresh pending value per topic and a separate QoS 0 session.
13. [MQTT value mapping](adr/0015-mqtt-value-map.md) for RAW and JSON states with numeric fallback.
14. [Linux serial SML](adr/0016-serial-sml.md) and the v2.0 migration guide.
15. [Ecowitt HTTP input](adr/0017-ecowitt.md) with shared listeners, multiple stations per endpoint and selectable metric or imperial output.
16. [RAM windows](adr/0018-ram-windows.md) and [retained MQTT displays](adr/0019-mqtt-display.md).
17. [Directed MQTT messages](adr/0020-forwarding.md), observer status, WSS and MeshCore authentication.

## Potential ports after v2.0

Direct Tibber Pulse IR support should address both firmware generations. Test binary SML from the [legacy reader](https://github.com/micw/tibber-pulse-reader) via `/data.json` and the [newer `/node_data.json` path](https://github.com/tomquist/AstraMeter/issues/685) with the selected node ID. For the [WebSocket transport](https://github.com/micw/tibber-pulse-reader/issues/26), verify local token authentication, `/ws?kind=raw`, node selection, fragmentation, no-data timeouts and reconnection. Do not assume one firmware's handshake works on all versions, silently fall back to weaker authentication or send credentials to a different host. No direct bridge support is claimed in v2.0. Native Victron adapters remain deferred.

## Operational migration

**Cutover gate.** Compare required series, labels, units, timestamps and published topics against isolated reference outputs. Confirm separately whether any other Java adapters are required. Obtain explicit approval, establish rollback and keep a single writer per production series or topic.

These are planning proposals, not deployment or release authorization. No automatic migration or persistent delivery guarantee.

## Deferred optimizations

**Adaptive register reads.** Compare adjacent and gapped blocks with individual reads per unit. Test unsupported addresses, split fallback and unchanged output order with a synthetic peer before considering an opt-in policy. Do not retry transport errors by issuing more reads. This is not a prerequisite for migration.
