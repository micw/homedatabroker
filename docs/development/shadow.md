# Solar shadow: local preparation only

Use [the regular chart](../../helm/homedatabroker/Chart.yaml) from the Rust branch with a **new release name and isolated namespace**, never as an upgrade of the Java release. The Java chart remains on `master`. Keep the comparison environment, image and target in the deployment repository, not a second chart. The following checks do not publish an image, install a chart or contact any MQTT broker or metrics server.

## Offline application check and local rendering

From the repository root, with Cargo dependencies cached, Helm 3 and Python with PyYAML:

```sh
chart=helm/homedatabroker
cargo run --offline --locked -- validate --config tests/fixtures/solar.yaml
python3 tests/chart.py
# Inline config map: public test data only.
{ echo 'config:'; sed 's/^/  /' tests/fixtures/solar.yaml; } | \
  helm template solar-qa "$chart" --set image.tag=shadow-local -f -

# Alternative: reference a pre-existing Secret by name only.
settings=image.repository=homedatabroker-rust,image.tag=shadow-local,existingSecret=solar-qa-v1
helm lint --strict "$chart" --set "$settings"
helm template solar-qa "$chart" --set "$settings"
```

Expect one Deployment in both cases. Inline `config` also renders a release-owned Secret and updates the Pod checksum on changes. The [five-route test fixture](../../tests/fixtures/solar.yaml) uses `.invalid` endpoints. The chart requires exactly one config source and an explicit `image.tag`; it does not restrict tag names. Verify the repository and pin a Rust build, not the Java `master` image. The local tag is only for QA.

With `config`, use an encrypted values source such as Kuploy. Protect decrypted values files, rendered manifests and Helm history as secrets: base64 is not encryption. Never commit plaintext credentials or pass them on the command line. To keep credentials out of Helm history, use `existingSecret` instead. Provide one self-contained HDB YAML document in key `config.yaml` in the same namespace. The Secret must already exist and include that key; there is no fallback. When switching from inline configuration, use a distinct external name: Helm removes the old release-owned `<fullname>-config` Secret during the upgrade. The read-only `subPath` mount does not hot-reload. Rotate by referencing a new versioned Secret name, which changes the Pod template. Retain the previous version for recovery.

## Local image smoke check

The [Dockerfile](../../Dockerfile) builds the locked root binary with the Rust toolchain and a C compiler, not the Java tree. The [context allowlist](../../.dockerignore) excludes local configuration, `poc/`, build output and tests outside the source trees. The nonroot Debian runtime includes system CA certificates and `Europe/Berlin` timezone data. Building requires approved access to base images, Debian packages and Cargo dependencies; the smoke check itself runs without networking:

```sh
docker build -t homedatabroker-rust:shadow-local .
# Only this public, credential-free example: allow container UID 10001 to read it.
chmod 0644 tests/fixtures/solar.yaml
docker run --rm --network none --read-only \
  --mount "type=bind,src=$PWD/tests/fixtures/solar.yaml,dst=/app/config.yaml,readonly" \
  homedatabroker-rust:shadow-local validate --config /app/config.yaml
```

The image defaults to `run --config /app/config.yaml`. The chart additionally sets `--health-listen 0.0.0.0:8080` for kubelet probes, without a Service or Ingress. Restrict pod network access accordingly. `/health/live` and `/health/ready` indicate local progress and startup, not delivery. Check both while disconnected, idle and retrying against **loopback test doubles only**; a shutdown must turn readiness off. Allow the [20 s total drain](../adr/0005-runtime.md) inside the 30 s termination grace period. Record rejected, unsent and uncertain outcomes; retries can duplicate samples.

## Comparison and rollback gates (future owner approval required)

1. First use synthetic input and an isolated VictoriaMetrics matching the target version. Check [HTTP behavior](../adr/0007-http-output.md), including verified HTTPS, retries, repeated samples in one second, invalid-row counters and actual stored timestamps. A 2xx response alone is insufficient.
2. Before any daylight comparison, review a distinct MQTT client identity and independent non-shared subscriptions, read-only broker permissions and a **separate shadow destination** with no write access to production series. Never reuse the incumbent client ID. Verify isolation outside the chart: it cannot inspect the Secret. Use a single replica, no autoscaling. `Recreate` accepts a gap to avoid overlapping revisions; it is not fencing against concurrent releases, manual pod replacement or a lost node. Readiness does not pause intake.
3. Compare a full daylight window with the incumbent by [series](../adr/0004-routing.md): `power`, `yieldtotal`, `yieldday`, `frequency` and `temperature`; the last two only on channel `0`. Check `type=solar`, meter and exact channel strings (`01` vs `1`), multiple devices, values, sample counts, gaps, duplicates and Unix-second timestamps allowing measured reception skew. Record losses and retry uncertainty. Investigate discrepancies before proceeding.
4. Abort a shadow trial by stopping only the shadow writer and confirming it has exited; the incumbent continues unchanged. For a separately approved cutover, stop and verify removal of **only solar** from the old bridge before enabling the Rust production writer. Keep heating and sockets on the old bridge. Roll back in reverse: stop and verify absence of the Rust writer before restoring the old solar mappings. Account for the gap; no automatic replay is guaranteed.
