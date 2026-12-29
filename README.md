# HomeDataBroker

This branch is the Rust rewrite in progress. Use stable Rust (edition 2024), rustfmt and Clippy. Run `./check` for local verification. See the [roadmap](docs/roadmap.md) and [migration contract](docs/adr/0001-migration.md). No production cutover yet.

## Run the local test pipeline

```sh
cargo run --locked -- run --config tests/fixtures/dummy-console.yaml
```

This produces `dummy.dummy1` and `dummy.dummy3` every two seconds, not the unmapped `dummy.dummy2`. Lines contain local ISO 8601 time with milliseconds and an explicit offset (e.g. `2026-12-29T18:32:00.001+01:00`), the exact reference, a synthetic number and the optional unit. Jiff uses the system time zone; install zoneinfo and set `TZ` as appropriate. Ctrl-C or SIGTERM on Unix stops input and gives all outputs a **shared** 20 seconds to finish. Local failure or incomplete drain exits nonzero. On exit, losses are reported as dropped, queued but unsent, or in flight with unknown outcome. Final stderr reporting is best effort (100 ms limit so a blocked log pipe cannot hang shutdown). There is no durable storage.

`run` currently supports only the test pipeline, **not** a general Spring cron scheduler. Use `*`, `*/N` (1–60) or a fixed second (0–59), then five `*` fields. Steps restart at minute boundaries. Unsupported expressions and nonpositive or nonfinite range widths fail before workers start. Values are deterministic test data in `[minValue, maxValue)`. Require at least one source and output. Limits: 32 sources, 8 outputs, 256 metrics per source, 256 bytes per source/metric ID or unit, 512 rules and 512 projected measurements per acquisition.

The current-thread Tokio runtime (MIT) provides async workers, timers, bounded channels and signal handling without a multithread executor. Each console output has a bounded FIFO (64 batches and 1 MiB estimated payload including in-flight data, not an RSS cap) and one blocking writer thread. Full queues reject newest deliveries independently. [ADR 0005](docs/adr/0005-runtime.md) describes the internal probes: local workers check in during healthy idle periods, but a stalled worker fails after 30 seconds. Remote state does not gate readiness. HTTP probes, MQTT and HTTPS are **not implemented yet**.

## Offline configuration check

```sh
cargo run --locked -- validate --config tests/fixtures/dummy-console.yaml
```

Only `dummy` inputs and `console` outputs are currently supported. The command checks YAML structure, fields and types without starting a broker. It does **not** evaluate cron syntax, resolve metric references or check numeric bounds against one another. Exit 0: valid; 1: configuration errors; 2: incorrect invocation. Diagnostics use `file:line:column: path: reason`. No configuration dump.

Use a trusted local configuration: relative includes are read at their declaration site, including repeated sections. Limits: 1 MiB per file, 8 MiB total input, 64 file visits, 16 nested files including the root, 64 YAML levels, an 8 MiB per-document node/scalar budget including alias expansion, and the first 100 diagnostics. See [the configuration contract](docs/adr/0002-config.md) for intentional differences from Java.

## Routing library

Source IDs cannot contain dots. `mqtt.wetter.temp` selects metric `wetter.temp` of source `mqtt`. `Plan::router()` compiles console references separately from `validate`; it checks the shape of the reference, not whether the source is active. `Router::route` takes one acquisition and returns a batch per matched output without doing I/O.

[Routing rules](docs/adr/0004-routing.md) for future OpenMetrics mappings support an optional `name`, `inheritLabels` (default true), and explicit `labels` that take precedence. These rules can be decoded independently; the CLI does not yet load MQTT or OpenMetrics components.

## Java reference (not Rust feature claims)

This is a middleware that will be able to read metrics from various sources, transform/aggregate it and write it back to various targets.

This project is in an early stage. My plan is to consolidate several of my similar projects into this one.

See [Examples.md](Examples.md) for configuration examples.

## Sources

### ModBus-TCP

This source can read ModBus registers via TCP (Modbus RTU over TCP). I use it already in production to read my Growatt TL3-X PV inverter via a PE11 RS485-to-Ethernet adapter.

No documentation available yet, see config.example.yaml for an example that works for my PV inverter.

### MQTT Source

This source is able to read arbitrary metrics from MQTT topics. Payload extraction is implemented for a few formats:

* RAW (each topic contains a number)
* SML (each topic contains a binary SML encoded message
* SML_HEX (like SML but the message is hex encoded)
* JSON

By using "MQTT Source" along with "OpenMetrics Http Output" you can now replace https://github.com/micw/mqtt2openmetrics with HomeDataBroker.

### Tibber Pulse HTTP

This source allows to read SML directly from a Tibber Pulse device. It allows to replace https://github.com/micw/tibber-pulse-reader with HomeDataBroker.

## Aggregation

The aggregation source can run calculations on other sources. It has two modes of operation:

### externally triggered aggregations

In this mode, each new input value results in a new output value. Optionally the output can be delayed, so that several inputs that updates the values within a timeframe are aggregates into one output.

TODO: this is not implemented yet!

### cron triggered aggregations

In this mode, all input values are collected. Every defined interval, the aggregation is evaluated and a new output value is published.


## Outputs

### OpenMetrics Http Output

Sends metrics in OpenMetrics format to a HTTP endpoint (e.g. for Victoria Metrics, see  https://docs.victoriametrics.com/#how-to-import-data-in-prometheus-exposition-format).

Supports HTTP(s) and optional basic authentication.

No documentation available yet, see config.example.yaml for an example that works for my PV inverter.

#### Persistence (planned)

When this feature is in place, OpenMetrics Http Output will be able to persist metrics if the endpoint is not available and batch-upload the outstanding metrics as soon as the endpoint is available again

### MQTT Output (work-in-progress)

This output will be able publish metrics via MQTT. MQTT works. Need to implement reconnenct handling, tests, docs.

### Victron Output

This output can be used to feed grid meter data into Victron Venus OS device. My personal use case is to provide grid data to my Victron Multiplus II battery inverter.


## Web UI

Metrics from all sources are exposed via HTTP on port 8080. To disable the webserver, set `spring.main.web-application-type=NONE` in application.yaml or via environment variable.

The following endpoints are available:

* `/healthcheck` - A simple endpoint that just returns 'OK' when the application runs
* `/rest/metrics/sources` - All metrics as REST endpoint (JSON)
* `/metrics/sources` - All metrics as OpenMetrics endpoint to be scraped by Prometheus

A minimal website to display the metrics from `/rest/metrics/sources` is available at `/`.
