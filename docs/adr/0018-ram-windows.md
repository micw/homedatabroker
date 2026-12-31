# 0018 — Windowed physical measurements in RAM

Extend [scheduled sums](0013-scheduled-sums.md) rather than reading a database or introducing a second scheduler. A restart loses all observations; use the first eligible sample immediately. Do not query history or require storage for a display. The first window is intentionally partial.

`last`, `avg`, `min`, `max` and `circularMean` take one physical `inputMetrics` reference. `inputLabels` defaults to the empty map and matches the entire series label set. This prevents a second station from changing another station’s state. The original sums remain unlabeled. A `last` result uses the latest arrival, not a sum default of zero. Missing/expired observations explicitly invalidate results on scheduled ticks. Commit the entire tick even when no values remain.

Each window operation requires a positive `window`. Membership uses monotonic receipt age ≤ window. `expireInputsAfter` requires at least one sufficiently recent contributing observation, without shortening the calculation interval. Snapshot the bounded queues under the same lock as latest values; do arithmetic after release. Up to 16 windows hold 4096 observations each. On eviction withhold a result while the missing sample could affect it; count overflow rather than publishing an incomplete statistic. Avoid per-series state for unconfigured observations.

`avg` sums decimals exactly and rounds recurring means half-even to 34 significant digits. Trigonometry alone uses finite floats. `circularMean` accepts degrees and an optional `weightMetric` from the same source and exact labels. Pair by occurrence within the same acquisition, not cached values or coincident timestamps. Ignore missing and nonpositive weights. A resultant vector of length ≤ 1e-12 times total weight has no direction. Emit degrees in [0,360), not a compass string; presentation belongs to the output.

Verify with injected monotonic clocks, label decoys, same-time separate acquisitions, weighted north crossings, cancellation, capacity recovery, decimal edge cases and the existing synthetic sum integration suite. No change to HTTP history or legacy MQTT wire semantics.
