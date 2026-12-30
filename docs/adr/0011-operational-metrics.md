# 0011 — Bounded operational telemetry

Implement M4 on the existing optional [probe listener](0005-runtime.md), not the historical [HTTP output](0007-http-output.md). GET `/metrics` serves Prometheus text 0.0.4 even during a downstream outage or drain. No new port, network check, task, dependency, configuration field or change to probe state. This is an unauthenticated operational endpoint: limit network access to trusted scrapers.

## Identity and lifetime

Use only zero-based `source` and `output` positions in the loaded plan (before splitting by kind), plus closed sets of `reason` and `result`. Reordering configuration changes the mapping. Never expose configured IDs, URLs, credentials, topics, series, payloads, timestamps from devices or error text. At most 32 sources and 8 outputs. One run-local snapshot per component per scrape, not a simultaneous transaction. Format after releasing short locks. Retain neither channel endpoints nor the configuration. Counters start at zero per process and saturate.

## Accounting

- Count measurements once before routing, including early MQTT publications and unmapped readings. A dummy has no connection gauge. MQTT is connected only after a complete current SUBACK, never during backoff; cancellation clears the gauge. Count retries when reconnecting, not when scheduling sleep. Count a failed MQTT session once, independent of diagnostic throttling. Count malformed matched payloads and fan-out protection separately. Ignored retained packets, empty lists and missing optional fields alone are not errors. Not every nonnumeric field is a decode error.
- Reuse the output queue counters, not a second accounting system. Admission pressure includes queued and in-flight work, including look-ahead and retries. Track monotonic enqueue instants only for live permits, with multiplicity: an invalid later delivery can settle before the oldest. Age is zero when empty. Report HTTP attempts including retries, not body lines or sleeps. Keep admission drops, local invalid lines, encoded oversize, accepted, rejected, unsent and uncertain outcomes distinct. Acceptance is not proof of durable storage.
- Do not gate local health on these metrics. Check mixed source order, subscription transitions, identical clocks, out-of-order settlement, cancellation, full queues, sibling isolation, retry, repeated scrapes, bounded series and redaction using synthetic tests and loopback only.
