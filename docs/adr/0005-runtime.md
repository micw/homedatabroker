# 0005 — Keep MQTT responsive when an output stalls

**Proposed, not implemented.** First target: the [solar bridge](0004-routing.md). The runtime owns I/O, task lifetime and health. Keep the existing model, router and offline `validate` independent of an async runtime. This PR adds no dependencies or deployment changes.

## Smallest useful runtime

```mermaid
flowchart LR
    M[Mosquitto] --> S[MQTT connection owner]
    subgraph Ingress
        S --> R[Decode and route inline]
    end
    R -->|try_send| Q1[Bounded FIFO A]
    R -->|try_send| Q2[Bounded FIFO B]
    Q1 --> A[HTTPS worker]
    Q2 --> B[Other output worker]
    S -.-> H[Local health snapshot]
    A -.-> H
    B -.-> H
```

- Use Tokio `current_thread` initially. One async task per MQTT connection owns polling, subscriptions and reconnect. One serial worker per output owns its client, batching and retries. The main task supervises worker exits and shutdown. No task per message, actor framework or network I/O in the router. Isolate blocking work, including potentially blocking console writes, off the executor. A single thread is a starting point, not a real-time guarantee.
- Build the whole route plan and validate local settings before opening connections. Start output receivers before inputs, but never wait for remote availability at startup. Route synchronously in the input task: the current router is stateless. Bound message size, decoded samples, label sizes and projected fan-out **before** expensive allocation; bound work per poll and yield under sustained load. If we add shared mutable aggregation state or cannot meet keepalive latency, revisit a separate single-writer task. No cross-source time ordering is promised.
- One bounded FIFO per destination. Submit one complete `Delivery` using `try_send`; never wait for a slow output from the MQTT loop. Limit both item count and memory (including in-flight requests and retry buffers). When full, keep older accepted work, reject the newest delivery **for that destination only**, count dropped batches and samples, continue fan-out. A closed receiver outside shutdown is an internal failure, not overload. This is best effort, not durable delivery. Do not copy this policy to future control outputs that need latest-only values.

## Connection and health contract

MQTT: `Connecting → Subscribing → Ready`. A TCP connection or CONNACK alone is insufficient. Verify successful SUBACK results for **all** configured filters of the current connection. On loss, timeout or refusal clear readiness immediately, invalidate old acknowledgements, then reconnect and resubscribe with cancellable capped exponential backoff and jitter. Avoid tight loops on repeated authentication failures. A quiet solar installation at night is not a failed connection. Process valid early publishes even while waiting for the last acknowledgement.

Keep a bounded snapshot per configured component, not per device label: state, last success, last failure category, reconnect count, queue occupancy and dropped sample count. Health reads are local, never network probes to dependencies. Omit credentials and raw payloads.

| Condition | Live | Ready | Recovery |
|---|---|---|---|
| Starting, MQTT disconnected or partly subscribed | yes | no | all subscriptions confirmed |
| Subscribed, workers accepting work, no samples yet | yes | yes | no first POST required |
| Temporary HTTPS failure, still buffering | yes | yes, degraded | confirmed send |
| Permanent delivery failure or capacity exhausted | yes | no | worker succeeds and has capacity again |
| Shutdown | yes until exit | no | none |
| Unexpected critical task exit or panic | fail process | no | external restart |

All configured bridge inputs and outputs are required initially. Readiness is the conjunction of their conditions and a running lifecycle; a successful worker must not clear another worker's failure. Latch congestion when the item or byte budget is exhausted or a delivery cannot fit. Clear it after a successful send with both budgets at or below half used. A single oversized delivery that cannot fit an empty queue is an input-limit error, not queue congestion. Track historical drops separately from current health. MQTT acknowledgements are not confirmation of HTTPS delivery. Expose `/health/live` and `/health/ready` (200 or 503) and keep `/healthcheck` as a liveness alias when HTTP is added. A stalled executor should time out the local probe. A remote outage must not cause a liveness restart.

## Shutdown and deployment

On SIGTERM or Ctrl-C, mark unready, stop new intake and reconnect attempts, close producers, then drain accepted work and flush partial HTTP batches under **one** deadline, including in-flight requests. Keep health responsive. Report unsent samples separately from requests of unknown outcome at timeout. Exit nonzero on internal failure or incomplete drain. Proposed drain budget: 20 s within a 30 s pod grace period. No replay guarantee after process death.

Readiness does not pause an MQTT subscriber. The existing Helm deployment has one replica but default rolling updates can overlap consumers. Before production, use a single active writer per series (e.g. `Recreate` with an accepted gap, plus an explicit old-to-new cutover) and a separate shadow destination. Probes and rollout policy belong to the deployment PR.

## Verification and later decisions

- With simulated time test partial SUBACK failure, reconnect, stale acknowledgements, quiet periods and cancellation in backoff. Verify independent component transitions and bounded status data.
- Stall sink A while sink B receives the same ordered acquisitions. Verify MQTT keepalive, exact per-sink drop counts, bounded memory, no partial deliveries, recovery and unexpected worker exit. Include oversize input and fan-out cases.
- Test shutdown during reconnect and a hanging POST, including queued and in-flight accounting. Test with loopback Mosquitto and a delayed HTTPS server before shadow operation.
- Defer exact byte/count limits, HTTP retry classifications, batching thresholds, durability, optional components and transport libraries. Set concrete limits before enabling the live bridge. No blanket task restart or persistent queue in this decision.
