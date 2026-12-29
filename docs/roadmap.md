# Rust migration

1. Local bootstrap, review process, coding rules and [compatibility contract](adr/0001-migration.md).
2. [Declarative configuration design and acceptance criteria](adr/0002-config.md).
3. Offline validation of a small real subset: dummy source and console output, with diagnostic and compatibility tests.
4. Measurement model, deterministic core, then a running dummy-to-console pipeline.
5. MQTT, HTTPS, reliability and parallel acceptance before replacing existing services.

No release or deployment is implied by these milestones. Protocol selection, scheduling, persistence and delivery guarantees are future decisions.
