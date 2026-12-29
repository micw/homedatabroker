# 0004 — Route solar measurements by name, preserve device identity

**Proposed, awaiting owner decision.** Scope: deterministic routing of [measurement batches](0003-measurement-model.md). No runtime, MQTT library, exporter, registry or new CLI behavior in this PR.

## Why exact rules suffice

The five solar topic filters already restrict the metric names. Devices and channels are dynamic, **not** five new rules per device. A dedicated MQTT source can construct labeled observations; the router needs no knowledge of topics, JSON or placeholders. This example describes the intended future configuration, not currently supported by `validate`:

```yaml
sources:
  - id: solar
    type: mqtt
    mqttHost: mosquitto
    subscribe:
      - topics:
          - solar/+/+/power
          - solar/+/+/yieldtotal
          - solar/+/+/yieldday
          - solar/+/0/frequency
          - solar/+/0/temperature
        metric: $(TOPIC:4)
        labels:
          type: solar
          meter: $(TOPIC:2)
          channel: $(TOPIC:3)
outputs:
  - id: vm
    type: openmetrics
    url: https://example.invalid/api/v1/import/prometheus
    metrics:
      - source: solar.power
      - source: solar.yieldtotal
      - source: solar.yieldday
      - source: solar.frequency
      - source: solar.temperature
```

For `solar/WR17/01/power` with payload `427.5`, the source produces `(solar, power, {type: solar, meter: WR17, channel: "01"})`. The destination series is `power{channel="01",meter="WR17",type="solar"}`. Neither the source ID nor the unit becomes an extra label. Keep the observation's value and timestamp. The narrower input filters for frequency and temperature still apply.

## Proposed rules

1. Select the exact **source and metric name**, case-sensitive, regardless of label set. Keep `source` literal as in Java. `solar.*` is not a wildcard; MQTT `+` belongs to input filtering only. No label predicates or regexes. An unlisted metric is not exported. A new meter on a listed metric needs no config change.
2. The core compares typed identifiers. At the configuration boundary match the full `sourceId + "."` prefix of active sources after includes, leaving a nonempty metric name including any dots. Require a unique candidate during route planning. If both `roof` and `roof.east` could own `roof.east.power`, report ambiguity at the reference rather than guess. This is a proposed stricter check than Java's concatenated lookup; review before adoption. Structural `validate` remains separate from planning. A metric need not have been observed yet.
3. For each observation in acquisition order, deliver to **every** matching rule in declaration order. Do not deduplicate observations or stop at the first subscription. Group a destination's matched observations from one acquisition together, retain receipt time, skip empty groups. This does not prescribe HTTP transport batching.
4. OpenMetrics projection is local to that rule: use the incoming name unless `name` specifies a literal replacement. Carry the original labels and add disjoint static `labels`. Existing unlabeled inputs with explicit `name` and `labels` produce the same series as before. If a static label reuses any incoming key, reject that projection with a diagnostic, not the other rules or the whole acquisition. Reject known conflicts when planning; for dynamic conflicts report a counted error without dumping values. Never mutate the input. No silent override, label dropping or automatic source prefix.

## Tradeoffs and tests for the implementation PR

Five lines cost more than `allFrom: solar` but make the export set explicit. A broad selector could unexpectedly forward new names, or collapse multiple metrics under a constant rename. Defer it until needed. Exact rules bound the name set, **not** the number of devices. Do not retain a growing table of observed label sets in the router. Decide ingress limits and handling of invalid topic fields before deployment.

Test two meters on the same channel, `01` versus `1`, dotted IDs/names and ambiguity, unlisted names, literal `*`, unchanged legacy mappings, repeated keys and fan-out order, isolated label conflicts and no mutation. Compare all five emitted series against the solar mapping of the old bridge before cutover. The bridge's YAML is migrated once, not accepted as a second configuration language.
