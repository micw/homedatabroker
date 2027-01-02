# HomeDataBroker v2.1

HomeDataBroker collects measurements from meters and home automation devices, computes scheduled aggregates and sends readings to MQTT, the console or a time-series database such as VictoriaMetrics. **Version 2.1 adds Ecowitt uploads, in-memory windows, retained JSON displays and one-way MQTT forwarding for MeshCore observers.** No JVM is required.

## Why Rust? About 98.6% less memory in one installation

In my home installation, the Java broker averaged **177.64 MiB** of container working set. Its Rust replacement averaged **2.55 MiB**, including the MQTT bridge workload previously handled by a separate process. The previous pair together averaged 179.83 MiB. These are production observations, not a controlled benchmark or a memory limit recommendation.

I compared 60 samples of `container_memory_working_set_bytes` per container at 30-second intervals in separate 30-minute windows on December 31, 2026. The Rust measurement was taken on the pre-release state-mapping build without a serial reader. Device activity, configuration, buffered output and uptime affect memory use. I measured memory use, not CPU savings.

## Upgrading from Java

| Area | Available in v2.1 | Not carried over or changed |
| --- | --- | --- |
| MQTT input | RAW, JSON, SML, SML_HEX, MESSAGE, TLS, per-field labels, device timestamps and state-to-number mapping | Retained snapshots are ignored by default; only numeric mappings can opt in with `retained: accept`. |
| Electricity meters | [Linux serial SML](#serial-sml-on-linux) and SML over MQTT | No direct `tibber-pulse-http` or Pulse Bridge WebSocket client. Both old and new firmware need consideration for a future port. |
| Modbus | Read-only TCP and UDP input registers (FC04) | Port now defaults to 502 instead of 509. Set it explicitly when migrating. |
| Calculations | Scheduled sums, RAM windows, input expiry, strict or partial results; dummy input for testing | Only the documented seconds-based cron subset, not arbitrary Spring schedules. |
| Outputs | Console, batched HTTP(S) `openmetrics` push and MQTT | Plain MQTT metrics remain QoS 0, non-retained. JSON states and message forwarding use QoS 1. No durable replay. |
| Victron | Standard Modbus and MQTT where applicable | No `victron-dbus`, `victron-dbus-gridmeter` or `victron-mqtt-gridmeter` adapters. Plain MQTT is not a drop-in replacement for their protocol. |
| Web | Optional health probes, `/healthcheck` and operational `/metrics` | No Java web UI, `/metrics/sources` or `/rest/metrics/sources`. Operational metrics are not sensor readings. |

**Missing a feature?** I'm happy to add new features or port features from the Java version if you need them. [Open an issue](https://github.com/micw/homedatabroker/issues/new) describing your use case, device and firmware, expected output and a sanitized example. Please omit credentials, device IDs and raw meter captures.

Validate a private copy of your configuration first. Compare outputs in isolation and stop the old writer before starting its replacement. See the [cutover guide](docs/development/cutover.md), [Java reference](https://github.com/micw/homedatabroker/tree/3ad894482670010d761ce59085c2ddd6fc4edebf) and [roadmap](docs/roadmap.md).

## Quick start

With current stable Rust, try the [local example](config.example.yaml) without devices, credentials or network services. Stop with Ctrl-C.

```sh
cargo build --release --locked
target/release/homedatabroker --version
target/release/homedatabroker validate --config config.example.yaml
target/release/homedatabroker run --config config.example.yaml
```

See [more examples](Examples.md). For development, install rustfmt and Clippy and run `./check`.

## Container images

```sh
docker run --rm ghcr.io/micw/homedatabroker:2.1.0 --version
```

The Linux amd64 release is available as `2.1.0`, `2.1` and `latest`. **`latest` now selects Rust, not Java.** The historical `master` image tag is not updated by the Rust pipeline. For Java sources, see [legacy/java](https://github.com/micw/homedatabroker/tree/legacy/java). Pin a specific version or digest for production and retain the previous digest for rollback.

Pull requests to `master` and pushes to `rust/**` run checks without publishing. A successful `master` build publishes `sha-<full commit>` and the moving `rust` tag. To release, wait for that publication, then tag the same `master` commit with the package version prefixed by `v` (for example `v2.1` for `2.1.0`). Release tags promote the verified image without rebuilding. Publishing an image does not deploy it.

## MQTT → VictoriaMetrics

The [five-route solar example](tests/fixtures/solar.yaml) uses reserved `.invalid` hosts. Validate it offline, then prepare a private copy with a test MQTT broker and an isolated import destination. Do not send shadow samples into the production series. See [parallel operation and rollback](docs/development/shadow.md).

```sh
cargo run --locked -- validate --config tests/fixtures/solar.yaml
# Only after preparing a local test configuration:
cargo run --locked -- run --config /path/to/solar.yaml --health-listen 127.0.0.1:8080
```

- [MQTT](docs/adr/0006-mqtt.md): clean session, reconnect and resubscription, optional `mqttTls`, `mqttPort`, `mqttUsername` and `mqttPassword`. `extract: RAW`, `qos: 2` and `retained: ignore` by default. Use `retained: accept` to restore Java snapshot behavior. MQTT wildcards are not output selectors. `$(TOPIC:n)` is one-based; `$(VALUE)` is the numeric payload. Per source: 32 subscriptions, 256 metric mappings and 64 filters; topics up to 1024 bytes, 16 labels per mapping, templates and expanded fields up to 256 bytes. JSON and SML extraction are described below. [MQTT publishing](#mqtt-output) uses a separate session.
- [HTTP push](docs/adr/0007-http-output.md): `type: openmetrics`, Prometheus text import, Unix seconds. Basic auth when both credentials are nonblank. Plain HTTP exposes credentials; prefer HTTPS. Rustls checks system roots. No redirects. Enter an absolute URL with an already encoded path/query and no userinfo, fragment or dot segments.
- Each HTTP output combines deliveries (defaults: `batch.flushInterval: 1s`, `batch.maxSamples: 256`, `batch.maxBytes: 256KiB`) independently of its backlog limits (`queue.maxBatches: 1024`, `queue.maxBytes: 4MiB`). Durations support integer ms/s/m; sizes support bytes, KiB and MiB. Temporary failures retry the identical body indefinitely with backoff, so duplicates are possible. Full queues reject newest arrivals only at that destination; terminal failures discard the affected request. No disk replay.
- No HTTP listener unless explicitly enabled. GET `/health/live` (also `/healthcheck`) and `/health/ready` report local process state, **not** downstream delivery. A disconnected broker or saturated output does not take the web interface offline.

### Operational metrics

With `--health-listen 127.0.0.1:8080`, run `curl -fsS http://127.0.0.1:8080/metrics` for a Prometheus text 0.0.4 snapshot. There is no separate port or authentication. Restrict access to trusted scrapers if listening beyond loopback. This endpoint reports broker operation, not sensor readings. A failed destination or lost MQTT session does not disable probes or scraping.

`source` and `output` are zero-based positions in the loaded configuration, not component IDs. Reordering components changes the mapping. Counters reset on process restart. See [ADR 0011](docs/adr/0011-operational-metrics.md).

| Metric | Meaning |
| --- | --- |
| `hdb_source_measurements_total` | Measurements produced before routing, including unmapped readings. |
| `hdb_aggregation_unavailable_total` | Scheduled results omitted per aggregation source: `reason="missing"` for strict inputs, `reason="overflow"` for arithmetic limits. |
| `hdb_source_connected` | 1 after a full MQTT SUBACK or a successful serial open, otherwise 0. |
| `hdb_source_reconnects_total` | MQTT or serial attempts after the first. |
| `hdb_source_errors_total` | `reason="poll"` per failed Modbus poll; `reason="session"` per failed MQTT or serial session; MQTT `decode`, `expansion` or `projection` at most once per reason per affected publication. Serial `decode` counts rejected framing or message candidates, not lost readings; `projection` counts over-limit batches. Ecowitt counts `auth` and `decode` rejections after transport checks and `projection` failures. |
| `hdb_output_connected` | MQTT outputs only: 1 after CONNACK until a session failure or shutdown. |
| `hdb_output_queue_batches`, `hdb_output_queue_bytes` | Outstanding delivery count and estimated bytes, including in-flight requests and retries. |
| `hdb_output_queue_oldest_seconds` | Age since admission of the oldest outstanding delivery, zero when empty. |
| `hdb_output_dropped_batches_total` | Deliveries refused at queue admission (capacity or size). |
| `hdb_output_requests_total`, `hdb_output_retries_total` | HTTP attempts and the subset that are retries. |
| `hdb_output_measurements_total` | Final `result`: `accepted`, `dropped` before admission, `invalid`, `oversize` after encoding, `rejected`, `unsent` or `unknown`. MQTT also reports `superseded` and `expired`; `accepted` means a local QoS 0 flush for plain MQTT or PUBACK for a retained state publication. A successful POST is not proof of storage. |

### Numeric values and delivery limits

The broker uses [one decimal type](docs/adr/0010-decimal-values.md). RAW and JSON numbers are parsed directly, including scientific notation. SML uses the integer coefficient and decimal exponent. Console and HTTP preserve fractional trailing zeros: `-1.2300e-2` becomes `-0.012300`. Do not depend on the old integer/float distinction when consuming text. Previously out-of-range integers may now participate in JSON iteration.

Input tokens are limited to 256 bytes and the absolute effective scale to 1024. Queues budget an extra 256 bytes per live sample for the decimal coefficient; the same byte limit may admit fewer samples. HTTP skips a value if conversion to binary64 overflows or rounds a nonzero number to zero. It sends the original decimal otherwise, even above 2⁵³. The database may still round it. Invalid samples count toward `invalid_samples` and trigger at most one warning per HTTP output every 30 seconds. Other samples and the console are independent.

### Socket meters: JSON and device time

The [socket fixture](tests/fixtures/sockets.yaml) maps `steckdose/+/SENSOR` using one `extract: JSON` subscription. For `steckdose/01/SENSOR` with `{"Time":"2024-01-01T01:00:00+01:00","ENERGY":{"Total":12.5,"Power":42,"Voltage":231}}`, all three observations share Unix second `1704067200` and labels `meter="01",type="steckdose"`. The fixture reads only the three configured values. Other fields do not produce additional observations.

Use either `metric` (one name, optional `value`) or `metrics` (a list of names and values), never both. The short form is a one-element list. Each mapping inherits `time`, `unit` and `labels` from the subscription; local values win, with labels merged by key. For example:

```yaml
- topics: [steckdose/+/SENSOR]
  extract: JSON
  time: $(JSON:Time)
  labels: {type: steckdose, meter: '$(TOPIC:2)'}
  metrics:
    - name: plug.power
      value: $(JSON:ENERGY.Power)
    - name: plug.voltage
      value: $(JSON:ENERGY.Voltage)
```

A direct field lookup is evaluated once per packet. To visit every numeric leaf instead, use `metric: plug.$(KEY)` with the default `value: $(VALUE)`. A key or value reference in any effective template triggers iteration for that mapping only. Java's `$(JSON:KEY)` still works as a deprecated alias in templates; use `$(JSON:$.KEY)` for the field literally named `KEY`. Literal/topic-only JSON templates retain Java's per-leaf repetition. `$(PAYLOAD)` reads the original UTF-8 message. RAW mappings always run once.

Optional `time: $(JSON:Time)` reads a date-time string from a flattened field. An explicit offset wins; local device time uses the system zone (set `TZ=Europe/Berlin` for these meters). Missing, invalid or unconfigured time uses packet reception time. [ADR 0008](docs/adr/0008-mqtt-json.md) covers numeric filtering, limits, arrays and DST. No JSONPath expressions or automatic epoch inference.

### MQTT states as numeric readings

Use `valueMap` on one RAW or JSON metric, or inside a `metrics` list entry. Quote the keys so other YAML tools preserve their spelling.

```yaml
- topics: [heating/boiler_data_dhw]
  extract: JSON
  metric: heating.parameter
  valueMap: {"on": 1, "off": 0, "true": 1, "false": 0}
  labels: {source: '$(TOPIC:2)', parameter: '$(KEY)'}
```

For `{"circ":"on","temp":51.2,"active":false,"mode":"comfort"}` this emits `circ=1`, `temp=51.2` and `active=0` as separate parameter series. Use `value: $(JSON:circ)` with a fixed `parameter: circ` label instead to select only that field. Use generic keys only for devices with a bounded set of parameter names.

Exact lookup on the rendered value takes precedence over decimal parsing. If neither matches, skip that observation without a decode error. No default zero. In mapped JSON value templates `$(VALUE)` visits bounded non-null scalars (including text and booleans); even skipped candidates count toward the expansion limit. Without `valueMap` the original numeric rules apply. See [ADR 0015](docs/adr/0015-mqtt-value-map.md).

### Smart meters: binary and hexadecimal SML

Use `extract: SML` for binary MQTT payloads or `SML_HEX` for a continuous hex string. The Java mapping works without a separate MQTT connection:

```yaml
- topics: [meter/+/sml]
  extract: SML_HEX
  metric: grid.$(SML:NAME)
  labels: {meter: '$(TOPIC:2)', obis: '$(SML:OBIS)'}
```

For source `mqtt`, select e.g. `{source: mqtt.grid.energyImportTotal, name: energyImportTotal}`. Each numeric reading supplies `$(VALUE)` and `$(UNIT)` by default. Names use the [Java-compatible OBIS table](src/sml.rs), falling back to the full OBIS code. Rename unknown codes to valid metric names for HTTP. `$(PAYLOAD)` and JSON placeholders are not available on SML mappings.

For MQTT only the first transport frame per publication is used. Transport and message CRCs must pass. Readings use receipt time; a seconds index is not a UTC timestamp. See [ADR 0009](docs/adr/0009-mqtt-sml.md) for the 64-bit integer and 256-reading limits.

## Serial SML on Linux

Use a dedicated serial reader for meters that continuously send binary SML telegrams. No MQTT broker is needed. The [complete example](tests/fixtures/serial.yaml) prints power and energy counters to the console.

```yaml
sources:
  - id: meter
    type: sml-serial
    connection:
      port: /dev/serial/by-id/example-reader
      baud: 9600
```

Set an absolute device path, preferably a stable symlink. The port uses raw 8N1 with no flow control; `baud` defaults to 9600. The broker reads only, without wake-up commands or protocol negotiation. Grant the service account access to just this device. Containers need the device passed through and appropriate group permissions; the Helm chart does not expose host devices by default.

Each valid telegram emits the same names, decimal values and units as the MQTT decoder, without a metric prefix or labels. Route `meter.powerTotal` or `meter.energyImportTotal` directly. Both CRCs must pass. After a broken transmission, the first complete, valid frame with readings wins, even if it is embedded in an unfinished frame. The source retries disconnected devices once a second. A connected but silent port is not proof of fresh data. See [ADR 0016](docs/adr/0016-serial-sml.md).

## Ecowitt weather stations (since v2.1)

No intermediate MQTT broker is required. Each source registers a POST path on an explicit IP and port. The broker binds once per address, even for multiple sources. Leave probes on a separate port.

```yaml
sources:
  - id: weather
    type: ecowitt
    unitSystem: metric
    listen: 127.0.0.1:8081
    path: /data/report/
    stations:
      - passkey: synthetic-east
        labels: {sensor: east}
      - passkey: synthetic-west
        labels: {sensor: west}
outputs:
  - id: history
    type: openmetrics
    url: http://127.0.0.1:8428/api/v1/import/prometheus
    metrics:
      - {source: weather.temp, name: temperature, labels: {loc: out}}
      - {source: weather.windspeed, name: wind_speed, labels: {time: instant}}
```

Configure either a single `passkey` (no station labels) or `stations` with 1–64 unique keys and distinct, nonempty static label sets. Quote keys as strings; do not put real keys in examples, labels, logs or URLs. OpenMetrics rules must preserve configured station labels, even for one labeled station. Ecowitt routes must produce distinct series after label projection across all outputs with the same normalized URL, regardless of credentials. Check URL aliases and non-Ecowitt writers separately. Use at most 16 static labels per output rule and 512 rules in the whole plan. Multi-station sources cannot use console or static MQTT targets because those outputs drop labels. Labeled observations do not feed unlabeled sums. The default `/data/report/` also accepts `/data/report`. Different sources may share a listener with different paths, not the same path. Do not send query parameters.

Send `application/x-www-form-urlencoded` with an exact `PASSKEY` field and imperial Ecowitt values. Success (204) means local processing, not confirmed storage. Unknown keys return 403. Unknown weather fields are ignored. Duplicate form keys, invalid encoding or a report with no usable measurements return 400. Each body is limited to 16 KiB, 256 fields, 128 bytes per name and 1024 per value. Requests time out after five seconds. Restrict HTTP to a trusted network; the station identifier is not transport security.

See the [single-station metric example](tests/fixtures/ecowitt.yaml) and [multi-station legacy example](tests/fixtures/ecowitt-multi.yaml). Use separate deployments and their respective historical labels when migrating. For Kubernetes, bind to `0.0.0.0:8081` and set `pushPorts: [8081]` in the [chart values](helm/homedatabroker/values.yaml). This creates an internal Service, not an Ingress. Switch the existing ingress only after comparing isolated outputs. Remove any superseded MQTT route for the same series before enabling the new writer.

`unitSystem` selects the **output** units for every station on this source. Use `metric` (default) or `imperial`. It does not change the station's imperial upload format. Two paths on the same listener can use different systems. Metric names are identical in both modes. A static OpenMetrics `unit` label is optional, but if present it must match the selected unit; it does not convert values.

| Measurements | `metric` | `imperial` |
| --- | --- | --- |
| `temp`, `tempin`, `feelslike`, `dewpoint` | °C | °F |
| `baromrel`, `baromabs` | hPa | inHg |
| `windspeed`, `windgust`, `maxdailygust` | km/h | mph |
| `rainrate` | mm/h | in/h |
| `eventrain`, `hourlyrain`, `dailyrain`, `weeklyrain`, `monthlyrain`, `yearlyrain`, `totalrain` | mm | in |
| `humidity`, `humidityin`, `winddir`, `solarradiation`, `uv`, `wh65batt` | %, %, °, W/m², 1, 1 | unchanged |

For example, `dailyrainin=1` becomes `dailyrain` with value `25.4` or `1`, never both. **Migration:** the older direct importer used inches for rain alongside otherwise metric weather data. Both examples select `metric`. The multi-station example adds `unit="mm"` or `unit="mm/h"` to distinguish new rain series from old unlabeled inches. Update dashboard selectors accordingly. For historical comparisons multiply only the old inch values by 25.4. No automatic history rewrite.

Dew point requires outdoor temperature and humidity ≥ 1%; feels-like temperature requires outdoor temperature, humidity and wind speed. Converted and derived temperatures round to 12 decimal places. Derived indices use floating-point weather formulas. See [field limits and conversions](src/ecowitt/weather.rs) and [ADR 0017](docs/adr/0017-ecowitt.md).

## Modbus TCP and UDP input

Validate the [read-only example](tests/fixtures/modbus.yaml) offline with `cargo run --locked -- validate --config tests/fixtures/modbus.yaml`. It uses a reserved host and synthetic registers. Both `modbus-tcp` and `modbus-udp` use MBAP framing, **not** RTU over TCP. Specify `connection.host` and optionally `connection.port` (default **502**, correcting the Java default of 509). `unitId` defaults to 0; set the actual unit required by your endpoint.

Each `type: input` metric reads one or two consecutive input registers (FC04) at the exact zero-based `register` address. `int16`, `uint16`, `int32` and `uint32` use big-endian byte and word order. `scale` is a signed power of ten (default 0, range −1024…1024). Example: register value `-123` with `scale: -1` yields `-12.3`. No grouping across metrics or writes.

Sources with the same transport, configured host and effective port share one worker and socket. It polls metrics in declaration order. A failure ends that source's current poll but leaves earlier readings intact; another unit can continue. The three-second deadline covers resolution, connection, request and response. Transport, timeout and malformed-frame failures discard the socket. A valid device exception keeps it. The next scheduled poll retries without replaying missed ticks. See [ADR 0012](docs/adr/0012-modbus-input.md).

## Scheduled sums

Run `cargo run --locked -- run --config tests/fixtures/aggregation.yaml` for a [local chained example](tests/fixtures/aggregation.yaml). A source with `type: aggregation` runs on `cron`. Each metric specifies `id`, `aggregation: sum`, a nonempty `inputMetrics` list and optionally `unit`, `expireInputsAfter` and `requireAllInputs`. Units are not converted.

Each reference selects exactly one **unlabeled** `source.metric` before output mapping. Dots after the first belong to the metric name. Repeating an input counts it twice. Only referenced inputs are retained; a missing update does not clear a reading. The last arrival wins. Expiry uses elapsed time since receipt, not device time. Exactly at the limit the value is still valid. Omit the limit for no expiry. Use e.g. `30s`, `500ms` or `PT1M` (bare integers are milliseconds).

By default, missing or expired inputs contribute nothing and an entirely missing set produces `0`. With `requireAllInputs: true`, any missing input makes the result unavailable. This immediately replaces its previous value for downstream sums; neither HTTP nor console receives a fake zero. A sum not due retains its previous state. Due dependencies are calculated first, regardless of YAML order, without waiting for physical sources scheduled at the same time. Results use the calculation timestamp. Cycles and duplicate result IDs within a source are rejected. Limits: 256 sums, 256 terms per sum and 4096 references per plan. See [ADR 0013](docs/adr/0013-scheduled-sums.md).

## RAM windows and retained JSON (since v2.1)

The [display example](tests/fixtures/display.yaml) uses two literal MQTT temperature subscriptions, one labeled Ecowitt station and one scheduled calculation. No MQTT subscription to the published topics, no database reads, no local data files. Start with an isolated broker: **the output owns and clears its retained topics**, including on a cold start or graceful shutdown.

- Use `last` for a single physical value, or `avg`, `min`, `max` and `circularMean` with a positive `window`. Each operation takes one physical `inputMetrics` reference. `inputLabels` selects an exact label set (default: no labels). Use a `weightMetric` for direction and speed reported together. Samples begin contributing immediately; a restart starts an empty window. At most 16 windows × 4096 samples. See [ADR 0018](docs/adr/0018-ram-windows.md).
- `expireInputsAfter` checks freshness at scheduled ticks. It does not shorten a window. An unavailable value is absent, not zero. Keep related fields on the same schedule for a coherent snapshot. Ignore retained sensor messages when a reconnect must not reset their age.
- Choose `messages` **instead of** `metrics` for a retained MQTT JSON output. It requires `qos: 1`, `retain: true`, `publishOnChange: true` and `availability.topic`. Define up to 16 messages with 1–32 fields each. Fields, gates and `requireSources` must refer to configured aggregation results. An absent optional field is omitted. An absent required field/source, empty object or oversized payload clears retained state.
- Numeric fields allow positive `divide` and `round` (0–12 fractional places). `rounding` defaults to `halfEven`; use `halfUp` with `round` for positive wind speeds. Division without `round` uses up to 12 fractional places. `format: compass16` converts degrees to a compass point. `whenAtLeast` tests the raw value, before conversion or rounding.
- The broker acknowledges retained publications with PUBACK. On reconnect the output refreshes all topics before announcing `online`. Subscribers must respect `offline`: a disconnected producer cannot clear stale broker state. `validate` rejects conflicting data or availability topics on the same configured host and port. Check aliases, bridges and other writers separately. See [ADR 0019](docs/adr/0019-mqtt-display.md).

## Plain MQTT output

```yaml
outputs:
  - id: state
    type: mqtt
    mqttHost: broker.example.invalid
    mqttTls: true
    maxAge: 30s
    metrics:
      - {source: combined.power, topic: energy/total/power}
```

Use the input's `mqttPort`, `mqttUsername` and `mqttPassword` conventions. Each output opens its own clean MQTT 3.1.1 session. Match `source.metric` exactly and send the plain decimal payload (no newline, unit, timestamp or labels) with QoS 0 and retain false. Labels do not distinguish targets. Use a unique literal topic (1–1024 bytes) per mapping. `run` rejects matching input filters on the same host and port; also check broker aliases, bridges and other writers yourself.

Unlike historical HTTP delivery, only the newest pending value per topic is kept, plus one attempted publish per output. `maxAge` defaults to 30s (integer ms/s/m, 1ms to 1440m). A pending value expires at that age since monotonic acquisition, not device time. An unavailable aggregate clears its pending value. Neither expiry nor invalidation sends a placeholder or clears existing retained broker state. Once a send starts it cannot be recalled. No replay of uncertain writes or guarantee of subscriber receipt. See [ADR 0014](docs/adr/0014-mqtt-output.md).

## Forward MQTT messages and MeshCore observer status (since v2.1)

Use [the MeshCore example](tests/fixtures/meshcore.yaml) for a one-way observer uplink. It is intentionally not runnable against a public broker. `validate` checks the plan offline; `run` checks mounted keys before connecting. For ordinary byte forwarding without MeshCore, omit `authentication` and `validate`, for example:

```yaml
sources:
  - id: local
    type: mqtt
    mqttHost: 127.0.0.1
    subscribe:
      - {topics: [sensor/events], extract: MESSAGE, message: events}
outputs:
  - id: uplink
    type: mqtt
    mqttHost: 127.0.0.1
    mqttPort: 1884
    maxInFlight: 32
    forward:
      - {source: local.events, topic: building/events, delivery: event, qos: 1, retain: false}
```

- Each `MESSAGE` mapping takes one literal topic, QoS 0 and `retained: ignore` by default and by design. Names must be unique within the source (1–64 ASCII letters, digits, dot, underscore or hyphen). `maxPayloadBytes` is 1–8192, default 8192. Payloads stay byte-for-byte intact, including binary data and identical events. This path does not generate numeric measurements.
- `forward` replaces `metrics` or `messages` on that output. Use up to 32 static routes per output. `delivery: event` publishes at QoS 1 without retain, in order, while connected. Each destination independently drops new events when disconnected or full (`maxInFlight`: 1–32, default 32). No disk queue, cross-session retry or exactly-once guarantee. Monitor `hdb_source_messages_total`, output outcomes, connection and queue metrics. Aliases, bridges and other writers must be checked separately.
- A single `delivery: state` route per output uses retained QoS 1, `expireAfter` (1ms–1440m, suffix ms/s/m), `onExpire: lastWill` and the same topic as the connection's retained QoS 1 `lastWill`. The latest fresh device status is replayed on reconnect; a new connection **does not** generate device `online`. A local device Will is forwarded just like any other live status. If the device stops reporting, the uplink publishes the fallback. On graceful shutdown it sends that payload explicitly; on connection loss the target broker issues the registered Will. `payload` is a flat JSON object of string fields; a whole value `$(NOW)` becomes UTC at CONNECT for the broker Will, or at send time for a local fallback. This is separate from the display's automatic `availability`.
- For secure WebSockets select `mqttTransport: websocket`, `mqttTls: true`, `mqttHost` without a scheme, optional `mqttPort` (443), `mqttPath` (`/`, no query) and optionally `mqttClientId`. Each target has a clean, publish-only session. Use a separate output per target and mount one trusted key pair per observer instance. Keep the existing local monitor path independent. Stop the old publisher for an identity before activating its replacement.
- `authentication.type: meshcore` requires WSS, a DNS host, an uppercase 64-digit hex `publicKey` and an absolute `privateKeyFile` containing a 128-digit hex expanded orlp key, **not** a seed or seed-plus-public-key. `publicKeyFile` optionally cross-checks the mount. Never put private keys in YAML or Git. Restart after rotating a key. The uplink signs a fresh 24-hour credential on each connect and renews after 23 hours. Use a reliable clock.
- `meshcorePacket` accepts a matching `origin_id`, string `origin`, `type: PACKET`, a 2–255 byte hex `raw` field and either `rx` or `tx` with packet type 4. `meshcoreStatus` accepts matching `online`/`offline` reports. Require unique JSON members. Use `expireAfter: 150s` for the observer. Protect local broker access: these filters do not prove who published a message. See [ADR 0020](docs/adr/0020-forwarding.md).

## Local acceptance tests

Build with `cargo build --locked` first. The following additional tests run on loopback with synthetic data. Use Linux, Python 3.11+, PyYAML, paho-mqtt 1.6, Europe/Berlin zoneinfo, Mosquitto 2.x and its CLI tools, OpenSSL 3 and the standalone VictoriaMetrics release specified in [the VM test](tests/victoria.py). No private configuration is needed.

```sh
python3 tests/solar.py
python3 -B tests/sml.py
python3 -B tests/serial.py
python3 -B tests/ecowitt.py
python3 -B tests/modbus.py
python3 -B tests/aggregation.py
python3 -B tests/publish.py
python3 -B tests/display.py
python3 -B tests/state_slow.py
python3 -B tests/forward.py
python3 -B tests/forward_pressure.py
python3 -B tests/forward_tls.py
python3 tests/tls.py --mqtt
python3 -B tests/victoria.py /path/to/victoria-metrics-prod target/debug/homedatabroker
cargo test --locked --test run -- --ignored
```

## Run the local test pipeline

```sh
cargo run --locked -- run --config tests/fixtures/dummy-console.yaml
```

This produces `dummy.dummy1` and `dummy.dummy3` every two seconds, not the unmapped `dummy.dummy2`. Lines contain local ISO 8601 time with milliseconds and an explicit offset (e.g. `2026-12-29T18:32:00.001+01:00`), the exact reference, a synthetic number and the optional unit. Jiff uses the system time zone; install zoneinfo and set `TZ` as appropriate. Ctrl-C or SIGTERM on Unix stops input and gives all outputs a **shared** 20 seconds to finish. Local failure or incomplete drain exits nonzero. On exit, losses are reported as dropped, queued but unsent, or in flight with unknown outcome. Final stderr reporting is best effort (100 ms limit so a blocked log pipe cannot hang shutdown). There is no durable storage.

Dummy, Modbus and aggregation sources implement a subset of Spring cron. Use `*`, `*/N`, a fixed second `s` or `s/N` (s: 0–59, N: 1–60), then five `*` fields. Steps restart at minute boundaries. For example, `14/15 * * * * *` fires at seconds 14, 29, 44 and 59. Unsupported expressions and nonpositive or nonfinite dummy range widths fail before workers start. Dummy values are deterministic test data in `[minValue, maxValue)`. Require at least one source and output. Limits: 32 sources, 8 outputs, 256 metrics per source, 256 bytes per source/metric ID or unit, 512 rules and 512 projected measurements per acquisition.

The current-thread Tokio runtime (MIT) provides async workers, timers, bounded channels and signal handling without a multithread executor. Each console output has a bounded FIFO (64 batches and 1 MiB estimated payload including in-flight data, not an RSS cap) and one blocking writer thread. Full queues reject newest deliveries independently. [ADR 0005](docs/adr/0005-runtime.md) describes the internal probes: local workers check in during healthy idle periods, but a stalled worker fails after 30 seconds. Remote connectivity and queue saturation belong in operational monitoring rather than liveness or readiness.

## Offline configuration check

```sh
cargo run --locked -- validate --config tests/fixtures/dummy-console.yaml
```

Supported: `dummy`, `ecowitt`, `modbus-tcp`, `modbus-udp`, `aggregation`, `sml-serial` (Linux) and `mqtt` (RAW, JSON, SML or SML_HEX) inputs, `console`, `openmetrics` and `mqtt` outputs. Validation checks YAML structure, Modbus schedules and register spans, aggregation schedules and dependency cycles without starting a broker. It does **not** evaluate dummy cron syntax, verify that a physical source will publish a referenced metric or compare dummy numeric bounds. Exit 0: valid; 1: configuration errors; 2: incorrect invocation. Diagnostics use `file:line:column: path: reason`. No configuration dump.

Use a trusted local configuration: relative includes are read at their declaration site, including repeated sections. Limits: 1 MiB per file, 8 MiB total input, 64 file visits, 16 nested files including the root, 64 YAML levels, an 8 MiB per-document node/scalar budget including alias expansion, and the first 100 diagnostics. See [the configuration contract](docs/adr/0002-config.md) for intentional differences from Java.

## Routing library

Source IDs cannot contain dots. `mqtt.wetter.temp` selects metric `wetter.temp` of source `mqtt`. `Plan::router()` compiles console references separately from `validate`; it checks the shape of the reference, not whether the source is active. `Router::route` takes one acquisition and returns a batch per matched output without doing I/O.

[Routing rules](docs/adr/0004-routing.md) for OpenMetrics mappings support an optional `name`, `inheritLabels` (default true), and explicit `labels` that take precedence.
