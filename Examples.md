# HomeDataBroker examples

Start with [the local demo](config.example.yaml). It generates two readings and computes their sum, with no network or device access. Stop with Ctrl-C.

```sh
cargo run --locked -- run --config config.example.yaml
```

Validate a configuration before running it. Validation does not connect to a device, broker or database. Copy examples into a private file and set real endpoints only when ready. Do not commit credentials.

| Example | What it shows |
| --- | --- |
| [Serial SML](tests/fixtures/serial.yaml) | Linux push reader → console. Replace the device path, not the source ID. |
| [MQTT solar](tests/fixtures/solar.yaml) | Wildcard subscriptions, meter and channel labels, HTTP import. |
| [Socket meters](tests/fixtures/sockets.yaml) | JSON field selection and device timestamps. |
| [Modbus](tests/fixtures/modbus.yaml) | Scheduled FC04 reads over IP. |
| [Scheduled sums](tests/fixtures/aggregation.yaml) | Chained calculations with per-consumer expiry. |
| [Ecowitt](tests/fixtures/ecowitt.yaml) | Single station, 11 metric weather series (since v2.1). |
| [Ecowitt multi-station](tests/fixtures/ecowitt-multi.yaml) | Two stations on the same path, metric rain separated from legacy inches (since v2.1). |
| [Weather display](tests/fixtures/display.yaml) | RAM windows, retained MQTT JSON and automatic availability. |
| [MeshCore observer](tests/fixtures/meshcore.yaml) | One-way WSS forwarding with a mounted identity and a separate connection Will. |

## SML via MQTT instead of a serial port

Replace the `sources` section of the [serial example](tests/fixtures/serial.yaml) with the following. The output routes stay the same because the source ID and metric names are unchanged.

```yaml
sources:
  - id: meter
    type: mqtt
    mqttHost: broker.example.invalid
    subscribe:
      - topics: [gridmeter/sensor/sml/state]
        extract: SML_HEX
        metric: $(SML:NAME)
```

Use `SML` instead for binary payloads. See the [OBIS aliases](src/sml.rs) and the [configuration guide](README.md) for units, state mapping and MQTT publishing. The [historical Java example](https://github.com/micw/homedatabroker/blob/3ad894482670010d761ce59085c2ddd6fc4edebf/config.example.yaml) is not a v2 configuration.
