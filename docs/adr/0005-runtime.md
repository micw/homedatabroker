# 0005 — Keep MQTT responsive when an output stalls

**Accepted for incremental implementation.** First target: the [solar bridge](0004-routing.md). The runtime owns I/O, task lifetime and health. Keep the existing model, router and offline `validate` independent of an async runtime. This PR adds no dependencies or deployment changes.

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

Separate **process liveness**, **pod readiness** and **component telemetry**. Neither probe contacts remote services or waits for the first observation.

- **Live:** the runtime and critical tasks can make local progress. Supervise unexpected exits and panics; fail the process rather than serve a false green status. A stalled executor must time out the probe. For a stuck critical task on an otherwise responsive executor, check progress against a local watchdog deadline, not the age of the last measurement. Healthy idle waits and reconnect backoff must remain distinguishable from a hang. Network operations need bounded timeouts.
- **Ready:** live, local startup complete and not stopping. A replacement can take over once its plan is valid, local workers and queues are running, and any configured web listener can serve requests. A bad local configuration or failed listener bind fails startup. Never gate web traffic or a rollout on an unrelated external interface, including one unavailable from the beginning.
- **Telemetry:** keep bounded state per configured component, not per device label. Expose connection state, last success, failure category, reconnects, queue occupancy and dropped batches/samples via monitoring later. Exclude credentials and raw payloads. MQTT acknowledgement is not proof of HTTPS delivery.

| Condition | Live | Ready | Response |
|---|---|---|---|
| Local initialization in progress | yes once responsive | no | wait for local startup |
| Running, MQTT disconnected, partly subscribed or quiet | yes | yes | retry connection/subscription if needed |
| Running, HTTPS unavailable, credentials refused or queue full | yes | yes | monitor failures and drops; keep other services running |
| Shutdown | yes while responsive | no | drain until deadline |
| Internal hang or unexpected critical task exit | no / timeout / process exit | no | external restart |

When HTTP is added, expose `/health/live` and `/health/ready` (200 or 503 when responsive); keep `/healthcheck` as a liveness alias. Do not equate MQTT state with pod readiness. MQTT goes `Connecting → Subscribing → Subscribed` only after successful SUBACKs for **all** filters on the current connection. On disconnect, timeout or refusal invalidate old acknowledgements, then reconnect and resubscribe with cancellable capped exponential backoff and jitter. Process valid early publishes while waiting for the last acknowledgement.

## Shutdown and deployment

On SIGTERM or Ctrl-C, mark unready, stop new intake and reconnect attempts, close producers, then drain accepted work and flush partial HTTP batches under **one** deadline, including in-flight requests. Keep health responsive. Report unsent samples separately from requests of unknown outcome at timeout. Exit nonzero on internal failure or incomplete drain. Proposed drain budget: 20 s within a 30 s pod grace period. No replay guarantee after process death.

Readiness does not pause an MQTT subscriber. The existing Helm deployment has one replica but default rolling updates can overlap consumers. Before production, use a single active writer per series (e.g. `Recreate` with an accepted gap, plus an explicit old-to-new cutover) and a separate shadow destination. Probes and rollout policy belong to the deployment PR.

## Verification and later decisions

- With simulated time test partial SUBACK failure, reconnect, stale acknowledgements, quiet periods and cancellation in backoff. Verify that the API stays usable and both probes succeed when MQTT is offline from startup, a subscription is refused or an output queue fills. Separately stall a critical task while the probe handler is responsive: both probes must fail. Check the transition to unready on shutdown.
- Stall sink A while sink B receives the same ordered acquisitions. Verify MQTT keepalive, exact per-sink drop counts, bounded memory, no partial deliveries, recovery and unexpected worker exit. Include oversize input and fan-out cases.
- Test shutdown during reconnect and a hanging POST, including queued and in-flight accounting. Test with loopback Mosquitto and a delayed HTTPS server before shadow operation.
- Defer exact byte/count limits, HTTP retry classifications, batching thresholds, durability, optional components and transport libraries. Set concrete limits before enabling the live bridge. No blanket task restart or persistent queue in this decision.
