"""Loopback solar acceptance: python3 tests/solar.py [--binary PATH].

Requires the assembled binary, mosquitto (-v subscription logs), paho-mqtt,
PyYAML, Europe/Berlin zone data and POSIX signals. Uses only synthetic config, credentials and measurements.
"""

import argparse
import base64
import os
import socket
import signal
import subprocess
import tempfile
import threading
import unittest
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from time import monotonic, sleep, time

import paho.mqtt.client as mqtt


HOST = "127.0.0.1"
PRIMARY = "/api/v1/import/prometheus?tenant=solar"
MIRROR = "/mirror"
AUTH = "Basic " + base64.b64encode(b"sun:synthetic-secret").decode()
METRICS = """      - source: solar.power
      - source: solar.yieldtotal
      - source: solar.yieldday
      - source: solar.frequency
      - source: solar.temperature"""


def config(port, http):
    return f"""sources:
  - id: solar
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {port}
    subscribe:
      - topics:
          - solar/+/+/power
          - solar/+/+/yieldtotal
          - solar/+/+/yieldday
          - solar/+/0/frequency
        metric: $(TOPIC:4)
        labels: {{type: solar, meter: '$(TOPIC:2)', channel: '$(TOPIC:3)'}}
      - topics:
          - solar/+/0/temperature
        qos: 1
        retained: accept
        metric: $(TOPIC:4)
        labels: {{type: solar, meter: '$(TOPIC:2)', channel: '$(TOPIC:3)'}}
outputs:
  - id: vm
    type: openmetrics
    url: http://{HOST}:{http}{PRIMARY}
    username: sun
    password: synthetic-secret
    batch: {{flushInterval: 5s, maxSamples: 2}}
    metrics:
{METRICS}
  - id: mirror
    type: openmetrics
    url: http://{HOST}:{http}{MIRROR}
    username: incomplete
    batch: {{maxSamples: 1}}
    metrics:
{METRICS}
"""


class Collector(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.connection.settimeout(2)
        size = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(size)
        with self.server.lock:
            entries = self.server.posts.setdefault(self.path, [])
            fail = self.path == PRIMARY and not entries
            entries.append((monotonic(), self.headers, body))
        if fail:
            self.server.release_primary.wait(timeout=8)
        self.send_response(503 if fail else 204)
        if fail:
            self.send_header("Retry-After", "2")
        self.end_headers()


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=3)


class Solar(unittest.TestCase):
    binary = "target/debug/homedatabroker"

    def setUp(self):
        self.deadline = monotonic() + 40
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.server = ThreadingHTTPServer((HOST, 0), Collector)
        self.server.posts = {PRIMARY: [], MIRROR: []}
        self.server.lock = threading.Lock()
        self.server.release_primary = threading.Event()
        self.server.release_primary.set()
        self.addCleanup(self.server.release_primary.set)
        self.addCleanup(self.server.server_close)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.shutdown)
        with socket.socket() as broker, socket.socket() as health:
            broker.bind((HOST, 0))
            health.bind((HOST, 0))
            self.port = broker.getsockname()[1]
            self.health = health.getsockname()[1]
        (self.root / "mosquitto.conf").write_text(
            f"listener {self.port} {HOST}\nallow_anonymous true\npersistence false\n"
        )
        self.yaml = self.root / "solar.yaml"
        self.yaml.write_text(config(self.port, self.server.server_port))
        self.app = None

    def launch(self, argv, logfile):
        # Do not let a developer's proxy settings route the test off loopback.
        env = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
        with logfile.open("wb") as log:
            proc = subprocess.Popen(argv, stdout=log, stderr=log, env=env, cwd=self.root)
        self.addCleanup(stop, proc)
        return proc

    def until(self, condition, what, timeout=8):
        end = min(monotonic() + timeout, self.deadline)
        while not condition():
            if self.app and self.app.poll() is not None:
                self.fail(f"broker exited ({self.app.returncode}): {self.app_log.read_text()[-2000:]}")
            if monotonic() >= end:
                self.fail(f"timeout: {what}; POST counts: {self.counts()}")
            sleep(0.01)

    def counts(self):
        with self.server.lock:
            return {k: len(v) for k, v in self.server.posts.items()}

    def mosquitto(self):
        self.log = self.root / "mqtt.log"
        proc = self.launch(["mosquitto", "-c", "mosquitto.conf", "-v"], self.log)
        self.until(lambda: " running" in self.log.read_text(), "Mosquitto startup")
        client = mqtt.Client(protocol=mqtt.MQTTv311)
        client.connect(HOST, self.port)
        self.addCleanup(client.disconnect)
        self.publisher = client
        return proc

    def subscribed(self):
        # A fresh log on restart excludes stale subscriptions; no startup sleep.
        def ready():
            log = self.log.read_text()
            return all(f"solar/{topic} (QoS {qos})" in log for topic, qos in [
                ("+/+/power", 2), ("+/+/yieldtotal", 2), ("+/+/yieldday", 2),
                ("+/0/frequency", 2), ("+/0/temperature", 1),
            ])
        self.until(ready, "all solar subscriptions at expected QoS", timeout=15)

    def publish(self, topic, payload, retain=False, *, prefix="solar/", qos=2):
        msg = self.publisher.publish(prefix + topic, payload, qos=qos, retain=retain)

        def acknowledged():
            self.assertEqual(self.publisher.loop(timeout=0.1), mqtt.MQTT_ERR_SUCCESS)
            return msg.is_published()

        self.until(acknowledged, f"QoS {qos} ack for {topic}", timeout=3)

    def healthy(self):
        for path in ("/health/live", "/health/ready", "/healthcheck"):
            client = HTTPConnection(HOST, self.health, timeout=1)
            try:
                client.request("GET", path)
                self.assertEqual(client.getresponse().status, 200, path)
            finally:
                client.close()

    def scrape(self):
        client = HTTPConnection(HOST, self.health, timeout=1)
        try:
            client.request("GET", "/metrics")
            response = client.getresponse()
            self.assertEqual(response.status, 200)
            self.assertEqual(response.headers.get_content_type(), "text/plain")
            self.assertEqual(response.headers.get_param("version"), "0.0.4")
            text = response.read().decode()
        finally:
            client.close()
        self.assertTrue(text.endswith("\n"))
        for marker in ("synthetic-secret", AUTH.split()[1], PRIMARY, "solar", "mirror", "WR17",
                       "not-a-number", "steckdose", "9007199254740993", HOST):
            self.assertNotIn(marker, text)
        self.assertNotRegex(text, r"\b(vm|sun|incomplete|sockets|debug)\b")
        samples = {}
        for line in text.splitlines():
            if not line or line.startswith("#"):
                continue
            series, value = line.split()
            self.assertTrue(series.endswith("}"), series)
            name, labels = series[:-1].split("{")
            # Label order is immaterial. Only configuration indices and fixed categories.
            fields = sorted(labels.split(","), key=lambda s: s.startswith(("reason=", "result=")))
            key = name + "{" + ",".join(fields) + "}"
            self.assertRegex(key, r'^hdb_(source_[a-z_]+\{source="0"|output_[a-z_]+\{output="[01]")'
                                  r'(,(reason|result)="[a-z_]+")?\}$')
            self.assertNotIn(key, samples)
            samples[key] = float(value)
        return samples

    def test_generic_heating_states_and_explicit_energy(self):
        self.yaml.write_text(f"""sources:
  - id: input
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {self.port}
    subscribe:
      - topics: [heating/boiler, heating/dhw]
        extract: JSON
        metric: heating.parameter
        labels: {{source: '$(TOPIC:2)', parameter: '$(KEY)'}}
        valueMap: {{"on": 1, "off": 0, "true": 1, "false": 0}}
      - topics: [heating/dhw]
        extract: JSON
        metric: heating.energy
        value: $(JSON:nrg)
        labels: {{channel: water}}
outputs:
  - id: sink
    type: openmetrics
    url: http://{HOST}:{self.server.server_port}{MIRROR}
    batch: {{flushInterval: 100ms}}
    metrics:
      - {{source: input.heating.parameter, name: heating_parameter_value}}
      - {{source: input.heating.energy, name: energy}}
""")
        self.mosquitto()
        self.app_log = self.root / 'app.log'
        self.app = self.launch([str(Path(self.binary).resolve()), 'run', '--config', self.yaml,
                                '--health-listen', f'{HOST}:{self.health}'], self.app_log)
        self.until(lambda: 'heating/dhw (QoS 2)' in self.log.read_text(), 'DHW subscription')
        self.publish('dhw', '{"nrg":12.50,"circ":"on","mode":"comfort","pump":false}', prefix='heating/')
        self.publish('dhw', '{"circ":"off","pump":true,"nrg":null}', prefix='heating/')
        self.publish('boiler', '{"temp":51.2}', prefix='heating/')
        self.until(lambda: self.scrape()['hdb_output_measurements_total{output="0",result="accepted"}'] == 7,
                   'all seven observations')
        with self.server.lock:
            lines = [line.rsplit(' ', 1)[0] for _, _, body in self.server.posts[MIRROR]
                     for line in body.decode().splitlines()]
        self.assertCountEqual(lines, [
            'heating_parameter_value{parameter="nrg",source="dhw"} 12.50',
            'heating_parameter_value{parameter="circ",source="dhw"} 1',
            'heating_parameter_value{parameter="circ",source="dhw"} 0',
            'heating_parameter_value{parameter="pump",source="dhw"} 0',
            'heating_parameter_value{parameter="pump",source="dhw"} 1',
            'heating_parameter_value{parameter="temp",source="boiler"} 51.2',
            'energy{channel="water"} 12.50',
        ])
        self.assertEqual(self.scrape()['hdb_source_errors_total{source="0",reason="decode"}'], 0)

    def test_backpressure_and_recovery(self):
        # An absent broker at startup and a stalled collector must not gate probes.
        self.yaml.write_text(config(self.port, self.server.server_port).replace(
            '    batch: {flushInterval: 5s, maxSamples: 2}',
            '    batch: {maxSamples: 1}\n    queue: {maxBatches: 2}'))
        self.app_log = self.root / 'app.log'
        self.app = self.launch([
            str(Path(self.binary).resolve()), 'run', '--config', self.yaml,
            '--health-listen', f'{HOST}:{self.health}',
        ], self.app_log)

        def ready():
            try:
                self.healthy()
                return True
            except (ConnectionRefusedError, AssertionError):
                return False

        self.until(ready, 'local readiness before MQTT startup')
        self.assertEqual(self.scrape()['hdb_source_connected{source="0"}'], 0)
        for method in ("POST", "HEAD"):
            client = HTTPConnection(HOST, self.health, timeout=1)
            try:
                client.request(method, "/metrics")
                self.assertEqual(client.getresponse().status, 404, method)
            finally:
                client.close()
        self.mosquitto()
        self.subscribed()
        # Hold the first request open until we have observed the full queue.
        self.server.release_primary.clear()
        for value in range(1, 6):
            self.publish('WR17/01/power', str(value))
        self.until(lambda: self.counts()[MIRROR] == 5, 'unaffected output')
        self.until(lambda: 'ERROR queue drop' in self.app_log.read_text(), 'overflow report')
        self.healthy()
        self.until(lambda: self.counts()[PRIMARY] == 1, 'in-flight request')
        oldest = 'hdb_output_queue_oldest_seconds{output="0"}'
        self.until(lambda: self.scrape()[oldest] > 0, 'oldest in-flight delivery age')
        full = self.scrape()
        self.assertEqual(full['hdb_source_connected{source="0"}'], 1)
        self.assertEqual(full['hdb_source_measurements_total{source="0"}'], 5)
        self.assertEqual(full['hdb_output_queue_batches{output="0"}'], 2)
        self.assertGreater(full['hdb_output_queue_bytes{output="0"}'], 0)
        self.assertEqual(full['hdb_output_dropped_batches_total{output="0"}'], 3)
        self.assertEqual(full['hdb_output_measurements_total{output="0",result="dropped"}'], 3)
        self.assertEqual(full['hdb_output_dropped_batches_total{output="1"}'], 0)
        self.server.release_primary.set()
        self.until(lambda: self.counts()[PRIMARY] == 3, 'successful retry and buffered delivery')
        self.publish('WR17/01/power', '6')
        self.until(lambda: self.counts()[PRIMARY] == 4, 'recovered destination')
        self.until(lambda: 'queue recovered' in self.app_log.read_text(), 'recovery report')

        def drained():
            snapshot = self.scrape()
            return all(snapshot[f'hdb_output_queue_batches{{output="{i}"}}'] == 0 for i in (0, 1))

        self.until(drained, 'both outputs settled')
        settled = self.scrape()
        self.assertEqual(settled[oldest], 0)
        self.assertEqual(settled['hdb_output_queue_bytes{output="0"}'], 0)
        self.assertEqual(settled['hdb_output_requests_total{output="0"}'], 4)
        self.assertEqual(settled['hdb_output_retries_total{output="0"}'], 1)
        self.assertEqual(settled['hdb_output_retries_total{output="1"}'], 0)
        self.assertEqual(settled['hdb_output_measurements_total{output="0",result="accepted"}'], 3)
        self.assertEqual(settled['hdb_output_measurements_total{output="1",result="accepted"}'], 6)
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=4), 0)
        for path, expected in [(PRIMARY, [1, 1, 2, 6]), (MIRROR, list(range(1, 7)))]:
            actual = [int(body.split()[1]) for _, _, body in self.server.posts[path]]
            self.assertEqual(actual, expected)
        log = self.app_log.read_text()
        self.assertIn('dropped_batches=3 dropped_samples=3', log)
        self.assertEqual(log.count('ERROR queue drop'), 1)

    def test_sockets(self):
        self.check_sockets(auto=False)

    def test_sockets_auto(self):
        self.check_sockets(auto=True)

    def launch_sockets(self, *, auto=False, console=False):
        import yaml

        cfg = yaml.safe_load(Path("tests/fixtures/sockets.yaml").read_text())
        source, = cfg["sources"]
        output, = cfg["outputs"]
        if auto:
            subscription, = source["subscribe"]
            del subscription["metrics"]
            subscription["metric"] = "$(JSON:KEY)"
            output["metrics"] = [
                {"source": "sockets.ENERGY.Total", "name": "totalEnergy"},
                {"source": "sockets.ENERGY.Power", "name": "power"},
                {"source": "sockets.ENERGY.Voltage", "name": "voltage"},
            ]
        if console:
            cfg["outputs"].append({
                "id": "debug", "type": "console", "metrics": [{"source": "sockets.plug.totalEnergy"}],
            })
        source.update(mqttHost=HOST, mqttPort=self.port)
        output.update(url=f"http://{HOST}:{self.server.server_port}{MIRROR}", batch={"maxSamples": 1})
        self.yaml.write_text(yaml.safe_dump(cfg, sort_keys=False))
        self.mosquitto()
        self.app_log = self.root / "app.log"
        self.app = self.launch([
            "env", "TZ=Europe/Berlin", str(Path(self.binary).resolve()), "run", "--config", self.yaml,
            "--health-listen", f"{HOST}:{self.health}",
        ], self.app_log)
        self.until(lambda: "steckdose/+/SENSOR (QoS 1)" in self.log.read_text(), "socket subscription")

        def send(payload):
            self.publish("steckdose/01/SENSOR", payload, prefix="", qos=1)

        return send

    def test_exact_decimals(self):
        send = self.launch_sockets(console=True)
        # Literal JSON numbers: never round through Python floats on either side.
        send('{"Time":"2024-01-01T00:00:00Z","ENERGY":'
             '{"Power":9007199254740993.12500,"Total":1e1024,"Voltage":0.000}}')
        send('{"Time":"2024-01-01T00:00:01Z","ENERGY":'
             '{"Power":-1.2300e-2,"Total":1e-1024,"Voltage":5e-324}}')
        self.until(lambda: self.counts()[MIRROR] >= 2, "valid decimal siblings")
        accepted = 'hdb_output_measurements_total{output="0",result="accepted"}'
        self.until(lambda: self.scrape()[accepted] == 4, "four accepted decimal siblings")
        snapshot = self.scrape()
        self.assertEqual(snapshot['hdb_source_measurements_total{source="0"}'], 6)
        self.assertEqual(snapshot['hdb_output_measurements_total{output="0",result="invalid"}'], 2)
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=3), 0)
        labels = '{meter="01",type="steckdose"}'
        self.assertEqual([body.decode() for _, _, body in self.server.posts[MIRROR]], [
            f"power{labels} 9007199254740993.12500 1704067200\n"
            f"voltage{labels} 0.000 1704067200\n",
            f"power{labels} -0.012300 1704067201\n"
            f"voltage{labels} 0.{'0' * 323}5 1704067201\n",
        ])
        log = self.app_log.read_text()
        self.assertEqual(log.count("WARN output[0] HTTP invalid"), 1)
        self.assertRegex(log, r"\binvalid_samples=2\b")
        console = [line for line in log.splitlines() if "sockets.plug.totalEnergy" in line]
        self.assertEqual(len(console), 2)
        self.assertIn("1" + "0" * 1024, console[0])
        self.assertIn("0." + "0" * 1023 + "1", console[1])

    def check_sockets(self, *, auto):
        import json
        from datetime import datetime

        send = self.launch_sockets(auto=auto)

        def body(stamp, total=True):
            labels = '{meter="01",type="steckdose"}'
            lines = f"power{labels} 42 {stamp}\n"
            if total:
                lines += f"totalEnergy{labels} 12.5 {stamp}\n"
            return (lines + f"voltage{labels} 231 {stamp}\n").encode()

        energy = {"Total": 12.5, "Power": 42, "Voltage": 231, "Current": 0.18}
        expected = []
        for device, offset in [("2024-01-15T12:00:00", "+01:00"),
                               ("2024-07-15T12:00:00", "+02:00"),
                               ("2024-07-15T12:00:00-03:00", "")]:
            send(json.dumps({"Time": device, "ENERGY": energy}))
            expected.append(body(int(datetime.fromisoformat(device + offset).timestamp())))
        send('{"ENERGY":{"Power":999},"secret":"broken-json-marker"')
        self.until(lambda: self.counts()[MIRROR] >= 3, "device times")
        for case, packet in [
            ("invalid time", {"Time": "bad-time-marker", "ENERGY": energy}),
            ("missing time", {"ENERGY": {"Power": 42, "Voltage": 231}}),
        ]:
            index = len(expected)
            start = int(time())
            send(json.dumps(packet))
            self.until(lambda: self.counts()[MIRROR] > index, case)
            end = int(time())
            stamp = int(self.server.posts[MIRROR][index][2].split()[2])
            self.assertTrue(start <= stamp <= end, (case, stamp))
            expected.append(body(stamp, total="Total" in packet["ENERGY"]))
        # One malformed document; a missing field is not a decode failure.
        self.assertEqual(self.scrape()['hdb_source_errors_total{source="0",reason="decode"}'], 1)
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=3), 0)
        self.assertEqual(self.counts(), {PRIMARY: 0, MIRROR: 5})
        bodies = [data for _, _, data in self.server.posts[MIRROR]]
        self.assertEqual(bodies, expected)
        diagnostics = self.app_log.read_text()
        for marker in ("broken-json-marker", "bad-time-marker", "steckdose/01/SENSOR", MIRROR):
            self.assertNotIn(marker, diagnostics)

    def test_solar(self):
        broker = self.mosquitto()
        self.publish("OLD/01/power", "999", retain=True)
        self.publish("WR17/0/temperature", "-3.5", retain=True)
        self.app_log = self.root / "app.log"
        start = int(time())
        self.app = self.launch([
            str(Path(self.binary).resolve()), "run", "--config", self.yaml,
            "--health-listen", f"{HOST}:{self.health}",
        ], self.app_log)
        self.subscribed()
        self.until(lambda: self.counts()[MIRROR] >= 1, "accepted retained temperature")
        self.publish("WR17/01/power", "427.5", retain=True)  # Live RETAIN is not replay.
        self.until(lambda: self.counts()[PRIMARY] >= 1, "sample-count flush", timeout=3)
        self.healthy()

        for bad in ("NaN", "1e999", "not-a-number", '{"value":5}', b"\xff", ""):
            self.publish("INVALID/0/power", bad)
        self.publish("WR17/1/frequency", "99")  # channel 0 only
        self.publish("WR18/01/power", "2.5")
        self.publish("WR17/1/yieldtotal", "9007199254740993")
        self.publish("WR17/01/yieldday", "0")
        self.publish("WR17/0/frequency", "5e1")
        self.until(lambda: self.counts()[MIRROR] >= 6, "mirror during primary outage")
        self.until(lambda: self.counts()[PRIMARY] >= 4, "retry and backlog drain")
        primary, mirror = self.server.posts[PRIMARY], self.server.posts[MIRROR]
        self.assertLess(mirror[5][0], primary[1][0], "blocked independent output")
        self.assertGreaterEqual(primary[1][0] - primary[0][0], 1.95, "ignored Retry-After")
        self.assertEqual(primary[0][2], primary[1][2], "retry changed the body")

        connected = 'hdb_source_connected{source="0"}'
        sessions = 'hdb_source_errors_total{source="0",reason="session"}'
        online = self.scrape()
        self.assertEqual(online[connected], 1)
        # 1e999 is a valid decimal rejected only by HTTP. Five other RAW
        # publications fail decoding. The ignored retained packet is neither.
        self.assertEqual(online['hdb_source_errors_total{source="0",reason="decode"}'], 5)
        self.assertEqual(online['hdb_source_measurements_total{source="0"}'], 7)
        self.publisher.disconnect()
        broker.terminate()
        broker.wait(timeout=3)
        self.until(lambda: self.scrape()[connected] == 0, 'MQTT disconnection')
        self.assertGreater(self.scrape()[sessions], online[sessions])
        self.healthy()
        self.mosquitto()
        self.subscribed()
        self.until(lambda: self.scrape()[connected] == 1, 'MQTT resubscription')
        self.publish("WR17/01/power", "428.5")
        self.until(lambda: self.counts()[MIRROR] >= 7, "measurement after resubscribe")
        self.assertEqual(len(primary), 4, "expected a partial primary batch")
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=3), 0, "SIGTERM must drain before timer")
        self.assertEqual(self.counts(), {PRIMARY: 5, MIRROR: 7})

        for path, entries in self.server.posts.items():
            for _, headers, body in entries:
                self.assertEqual(headers.get_all("Authorization"), [AUTH] if path == PRIMARY else None)
                self.assertEqual(headers["Content-Type"].lower(), "text/plain; charset=utf-8")
                self.assertTrue(body.endswith(b"\n"))
                self.assertNotIn(b"\r", body)
        self.assertEqual([r[2] for r in primary[1:]], [
            b"".join(r[2] for r in mirror[i:i+2]) for i in range(0, 7, 2)
        ])
        expected = [
            ("temperature", "WR17", "0", -3.5), ("power", "WR17", "01", 427.5),
            ("power", "WR18", "01", 2.5), ("yieldtotal", "WR17", "1", 9007199254740993),
            ("yieldday", "WR17", "01", 0), ("frequency", "WR17", "0", 50),
            ("power", "WR17", "01", 428.5),
        ]
        for (_, _, body), (name, meter, channel, value) in zip(mirror, expected):
            self.assertEqual(body.count(b"\n"), 1)
            series, number, stamp = body[:-1].decode().split(" ")
            self.assertEqual(series, f'{name}{{channel="{channel}",meter="{meter}",type="solar"}}')
            self.assertEqual(number, str(value))
            self.assertTrue(start <= int(stamp) <= int(time()), stamp)
        diagnostics = self.app_log.read_text()
        for secret in ("synthetic-secret", AUTH.split()[1], "not-a-number", PRIMARY):
            self.assertNotIn(secret, diagnostics)


def cancel(signum, _frame):
    raise SystemExit(128 + signum)


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, cancel)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", default=Solar.binary)
    Solar.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
