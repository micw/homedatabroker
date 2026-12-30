# Rust migration

1. Local bootstrap, review process, coding rules and [compatibility contract](adr/0001-migration.md).
2. [Declarative configuration design and acceptance criteria](adr/0002-config.md).
3. Offline validation of a small real subset: dummy source and console output, with diagnostic and compatibility tests.
4. [Measurement model](adr/0003-measurement-model.md) and [deterministic routing](adr/0004-routing.md).
5. [Runtime](adr/0005-runtime.md), [MQTT RAW](adr/0006-mqtt.md) → labeled solar measurements → [HTTP(S) import](adr/0007-http-output.md). Complete the [isolated daylight comparison](development/shadow.md) before owner-approved cutover.
6. [Socket-meter JSON and device time](adr/0008-mqtt-json.md), then heating mappings. Compare output series before retiring mqtt2openmetrics; migrate its configuration once, not its syntax. Gas meter excluded from this target.
7. [Binary and hexadecimal SML over MQTT](adr/0009-mqtt-sml.md). Validate against the Java decoder and an isolated importer before a separate meter cutover.

No release or deployment is implied by these milestones. Protocol selection, scheduling, persistence and delivery guarantees are future decisions.
