# 0013 — Scheduled decimal sums

Owner-approved M6. Extend the [runtime](0005-runtime.md), not output routing. Keep Java `type: aggregation`, `cron`, `metrics`, `id`, `inputMetrics`, `aggregation: sum`, optional `unit`, `requireAllInputs` (false) and `expireInputsAfter` (absent means no expiry). No expression language, unit conversion, extra listener, device polling or output changes.

## State and eligibility

- Compile exact `source.metric` references, split at the first dot. Unlike [output rules](0004-routing.md), a reference selects only an **unlabeled** measurement. No wildcard or dynamic series registry. Keep a single slot per selected key; repeated references contribute repeatedly as in Java. Missing inputs are not a startup dependency.
- Observe physical batches in arrival order before output projection, including unrouted measurements. Last arrival wins even if its device timestamp is older. An absent update leaves state alone. A produced unavailable result explicitly replaces an earlier value, including in an unrouted intermediate. Do not send a numeric sentinel to an output.
- Use monotonic `received_at` for input age, independently for each consumer. Age equal to the limit is still valid. No global expiry sweep: one input may remain usable for a different sum. Ignore missing and expired inputs by default, including returning a real zero when none are valid. In strict mode any missing or expired input makes the result unavailable.

## Evaluation and resource limits

- Build a stable topological order **per metric**, including references inside one source. Reject duplicate result names within a source and cycles before starting workers. Use one supervised scheduler with the [existing seconds cron subset](0012-modbus-input.md). Equal nominal deadlines use the same physical snapshot and clock pair. A due result is immediately visible to its dependants. A non-due result retains its prior state; no recursion or implicit recalculation. Physical polls racing a tick are not a barrier. Do not replay old intervals after a stall.
- Snapshot only configured physical slots under a short synchronous lock. Keep derived state scheduler-local. Never hold the lock over calculation, routing, I/O or awaits. Use the evaluation wall time for output timestamps and the evaluation monotonic instant for derived freshness. Publish on every due tick even if unchanged. Do not introduce a second lossy input queue.
- Bound the plan to 256 result metrics and 4096 input occurrences overall, with 1–256 terms per sum. Sum [decimals](0010-decimal-values.md) exactly, including cancellation, preserve fractional scale where representable and never round through binary floats. A final result exceeding the decimal budget is unavailable, not zero. Count arithmetic failures separately from strict missing results. No persistence across restarts.

Verify Java sum cases, reversed declarations, self/cross cycles, independent clocks and TTLs, stale replacement, partial zero, arithmetic boundaries, repeated updates, label isolation, unrouted inputs and ordinary delivery using synthetic packets and loopback only.
