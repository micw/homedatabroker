# 0007 — Deliver historical measurements over HTTP

**Draft.** The owner chose indefinite retry of transient failures with a bounded queue and independent flush thresholds. Numeric defaults and wire-format changes below are proposals. Target: VictoriaMetrics `/api/v1/import/prometheus`, starting with solar. No deployment, network client or new configuration support in this change. Independent of MQTT acknowledgement and the human-readable console timestamp.

## Reference and scope

Java reference `3ad8944`: `OpenMetricsPushOutput` reuses a client, sends one synchronous POST per value, optionally supplies Basic auth and logs HTTP/transport failures without redelivery. `OpenmetricsBuilder` emits Unix seconds, omits blank label pairs and does not escape values correctly. The separate mqtt2openmetrics bridge already sends multiple lines per incoming telegram. Keep the [HDB YAML contract](0001-migration.md) and [mapping rules](0004-routing.md), **not** the bridge's YAML. Preserve the configured URL, path, query, names, labels and measurement times. No extra unit or source labels, relabeling, aggregation or series deduplication.

## Wire contract

- Keep `type: openmetrics`, `url`, optional `username` and `password`, and `metrics` with `source`, `name`, `labels`, `inheritLabels` as in ADR 0004. A complete nonblank credential pair enables preemptive Basic auth. Reject incomplete credentials rather than silently sending anonymously. Allow HTTP without credentials; propose requiring HTTPS for Basic auth (intentional tightening). Verify hostname and system roots; no insecure mode, redirects, implicit environment proxy or library retries. Never log credentials, request/response bodies or full URLs.
- Send UTF-8 `text/plain; charset=utf-8`, one LF-terminated Prometheus import line per projected observation. This is the existing VictoriaMetrics import path, **not** a scrape endpoint, strict OpenMetrics exposition negotiation, Pushgateway replacement semantics or remote write. Use canonical `name{key="value"} value timestamp` or `name value timestamp`. Sort labels deterministically; escape backslash, double quote and LF. Omit blank pairs as Java did. Reject malformed names or line-breaking keys without silently normalizing them. Reject invalid static mappings during planning. If a dynamically produced sample cannot be encoded, isolate it locally, count it separately and keep valid siblings. Never POST an empty body.
- Format integers directly in decimal and finite floats with round-trip precision. Storage precision is a separate concern: the [VictoriaMetrics parser](https://github.com/VictoriaMetrics/VictoriaMetrics/blob/master/lib/protoparser/prometheus/parser.go) uses float64. Use each observation's [absolute timestamp](0003-measurement-model.md), never batch arrival, flush or retry time. Propose optional `timestampUnit: seconds | milliseconds` (seconds by default, Java epoch-second truncation; explicitly use milliseconds for the new solar deployment). The current VM parser interprets timestamps in the signed 32-bit range as seconds; verify actual stored instants against the target version. Do not rely on that heuristic for arbitrary endpoints or dates beyond the seconds range.

## Sending is independent of the overload limit

The **batch** controls when to send; the **queue** controls how much work to retain. The latter is not a target fill level. Both are optional per-output settings; old YAML needs no changes. Proposed defaults:

```yaml
batch:
  flushInterval: 1s
  maxSamples: 256
  maxBytes: 256KiB
queue:
  maxBatches: 1024
  maxBytes: 4MiB
```

A sample is one metric line. A queue item is one destination delivery, not a single line or HTTP request. With a healthy idle destination, a lone sample triggers a POST within the flush interval. Under load, reaching a batch threshold triggers an earlier POST. After recovery, combine already available backlog up to the batch limits without adding a fresh interval for every request. Never send an empty request.

If a new delivery cannot be admitted, drop only that delivery at that output. Count each rejected batch and sample. Log an error on the first drop, rate-limit summaries while losses continue, and log recovery with totals when admission resumes. Distinguish oversize deliveries from saturation. Do not log payloads or credentials or toggle pod readiness.

## Batching and ownership

One reusable async HTTP client and one serial worker per output, one request in flight. Candidate: `reqwest` with Rustls, no default features; validate dependency selection at implementation. [ADR 0005](0005-runtime.md) applies: accept or drop an entire destination delivery at queue admission; no blocking on other outputs. No persistent queue or exactly-once claim.

- Combine consecutive complete deliveries in FIFO order. Flush on the first of **1 s from the oldest enqueued delivery**, **256 samples** (target), **256 KiB encoded** (hard body limit), or producer EOF. No timer reset on arrivals. The timer limits intentional waiting, not backlog or retry time. Flush before adding a delivery that would exceed either size target; send a single larger sample-count delivery alone if it fits the byte limit. Reject and count a delivery that alone exceeds the hard byte limit; no arbitrary splitting or recursive 413 retries. Preserve repeated observations and timestamps.
- Keep queue charges through collection, retry and completion, including any look-ahead item. Suggested initial HTTP budget: 1,024 deliveries / 4 MiB estimated queued and in-flight model data, plus a bounded encoding workspace (one immutable body and at most one bounded candidate). Flush rather than waiting on a full budget. Track queue residence using a local monotonic enqueue instant, not device time. No unbounded response reads. Limits are per output, not RSS guarantees. Tune from measured arrival rates before rollout.

## Outcome and retry policy

| Event | Proposed action |
|---|---|
| 2xx, including 204 | Settle as HTTP accepted. No per-line or durable storage acknowledgement. |
| Transient connect/DNS failure, 408, 429, 500, 502, 503, 504 | Retry the same body indefinitely while running. Honor valid `Retry-After` on 429/503. |
| Lost response, request timeout or reset after possible transmission | Prefer retry for historical samples, accepting duplicates. Preserve identical bytes, labels and timestamps. |
| Other status incl. 3xx, 400, 401, 403, 413, or bad TLS certificate | No retry of this body. Record the error and rate-limit repeated failures per destination. No process restart. |

Proposed defaults: 3 s connect timeout and 10 s total **per attempt** including connect. No attempt count or age limit for transient failures during normal operation. Cancellable exponential backoff (1, 2, 4, … up to 30 s with jitter, longer if required by `Retry-After`). Keep the failed request at the head of the FIFO without re-enqueueing or appending newer samples. No separate retry queue or confirmation chain upstream. Later data cannot overtake the retry. This deliberately trades fresh history for older accepted observations during a prolonged outage. A persistent error misclassified as transient can stall this output indefinitely: report retry age and queue pressure. After terminal failure count the loss, release the batch and advance. Shutdown is the exception to indefinite retry.

Do not treat a dequeue as a send attempt. Extend the current `Pending` accounting before integration: distinguish dropped before admission, local rejection, never transmitted, HTTP accepted, HTTP rejected and unknown outcome after possible transmission. Count terminal sample outcomes once, and attempts/retries separately. An explicit error on a later attempt does not erase uncertainty about an earlier one. A successful retry can still duplicate an earlier partial import. Keep workers checking in during idle and bounded backoff; external failures never gate liveness or readiness.

Stop intake on shutdown, flush partial batches immediately and bound **all** attempts and waits by the one remaining 20 s shutdown deadline. Unsent and potentially transmitted work must remain distinguishable on cancellation. Incomplete drain exits nonzero. Use bounded diagnostics and per-output counters; no unbounded per-series error state.

## Acceptance and rollout gates

1. Compare sanitized Java fixtures with the Rust encoder (name, labels, numeric values and time), including all five solar mappings, two devices, channel `01`, escaping, malformed siblings, integer extremes and both timestamp modes. Keep credentials out of fixtures and diagnostics.
2. Use paused time and a loopback HTTP(S) collector to test flush thresholds, idle flush, FIFO under retry, identical retry bytes through an outage longer than 30 s, immediate backlog drain after recovery, rate-limited overflow logging, `Retry-After`, unauthorized/redirect/oversize responses, TLS verification, stalled peers, bounded memory, drop-newest isolation and SIGTERM during collection, send and backoff. Test that an unreachable server from startup does not prevent local readiness.
3. Import into an isolated VictoriaMetrics instance matching production and query the stored samples. The [import handler](https://github.com/VictoriaMetrics/VictoriaMetrics/blob/master/app/vminsert/prometheusimport/request_handler.go) can log line errors without rejecting the entire request. Check invalid-row counters and samples, not only 2xx. Verify batching with repeated series. No assumption of server-side deduplication.
4. Shadow solar through a daylight period to a separate destination, compare with the existing bridge by series, value, counts and time (allow measured reception skew). Only after owner approval remove the old solar mappings before enabling the new production writer. Keep heating and sockets on the old bridge. Roll back in reverse order. Do not publish both to the same production series concurrently.
