"""Synthetic Ecowitt + MQTT → retained JSON: python3 -B tests/display.py [--binary PATH].

Requires Mosquitto with verbose subscription logs, paho-mqtt and POSIX signals.
"""

import argparse
import json
import re
import socket
import subprocess
import tempfile
import unittest
from http.client import HTTPConnection
from pathlib import Path
from time import monotonic, sleep

import paho.mqtt.client as mqtt


HOST = '127.0.0.1'
WIND = 'display/wind'
TEMPS = 'display/temperatures'
STATUS = 'display/availability'


def config(port, push, expiry):
    return f"""sources:
  - id: weather
    type: ecowitt
    listen: '{HOST}:{push}'
    stations:
      - passkey: eastKey
        labels: {{sensor: east}}
      - passkey: westKey
        labels: {{sensor: west}}
      - passkey: extraKey
        labels: {{sensor: east, location: roof}}
  - id: thermometers
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {port}
    subscribe:
      - {{topics: [sensor/water], metric: water}}
      - {{topics: [sensor/air], metric: air}}
  - id: display
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - id: speed
        aggregation: avg
        inputMetrics: [weather.windspeed]
        inputLabels: {{sensor: east}}
        window: 10m
        expireInputsAfter: {expiry}
      - id: gust
        aggregation: max
        inputMetrics: [weather.windgust]
        inputLabels: {{sensor: east}}
        window: 10m
        expireInputsAfter: {expiry}
      - id: dir
        aggregation: circularMean
        inputMetrics: [weather.winddir]
        weightMetric: weather.windspeed
        inputLabels: {{sensor: east}}
        window: 10m
        expireInputsAfter: {expiry}
      - {{id: water, aggregation: last, inputMetrics: [thermometers.water], expireInputsAfter: {expiry}}}
      - {{id: air, aggregation: last, inputMetrics: [thermometers.air], expireInputsAfter: {expiry}}}
outputs:
  - id: screen
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {port}
    qos: 1
    retain: true
    publishOnChange: true
    availability: {{topic: {STATUS}}}
    messages:
      - topic: {WIND}
        format: JSON
        fields:
          speed_kn: {{source: display.speed, divide: 1.852, round: 0, required: true}}
          gust_kn: {{source: display.gust, divide: 1.852, round: 0, required: true}}
          direction:
            source: display.dir
            format: compass16
            whenAtLeast: {{source: display.speed, value: 1.852}}
      - topic: {TEMPS}
        format: JSON
        fields:
          water: {{source: display.water, required: true}}
          air: {{source: display.air, required: true}}
"""


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=3)


class Display(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.log = self.root / 'broker.log'
        self.app_log = self.root / 'app.log'
        self.app = None
        with socket.socket() as broker, socket.socket() as push:
            broker.bind((HOST, 0))
            push.bind((HOST, 0))
            self.port = broker.getsockname()[1]
            self.push = push.getsockname()[1]
        (self.root / 'mosquitto.conf').write_text(
            f'listener {self.port} {HOST}\nallow_anonymous true\npersistence false\n')
        self.broker()

    def launch(self, argv, logfile):
        with logfile.open('wb') as log:
            process = subprocess.Popen(argv, cwd=self.root, stdout=log, stderr=log)
        self.addCleanup(stop, process)
        return process

    def broker(self):
        self.mosquitto = self.launch(['mosquitto', '-c', 'mosquitto.conf', '-v'], self.log)
        end = monotonic() + 5
        while ' running' not in self.log.read_text():
            if self.mosquitto.poll() is not None or monotonic() >= end:
                self.fail(self.log.read_text())
            sleep(0.01)
        self.events = {WIND: [], TEMPS: [], STATUS: []}
        self.snapshots = 0
        self.client = mqtt.Client(protocol=mqtt.MQTTv311)
        self.client.on_message = self.receive
        self.client.connect(HOST, self.port)
        self.addCleanup(self.client.disconnect)

    def receive(self, client, userdata, message):
        self.assertEqual(message.qos, 1)
        if message.topic == 'display/barrier':
            self.barrier = True
            return
        value = message.payload.decode()
        if message.topic != STATUS:
            if value:
                value = json.loads(value)
                self.assertIsInstance(value, dict)
            else:
                value = None
        if message.retain:
            self.retained[message.topic] = value
        else:
            self.events[message.topic].append(value)

    def until(self, condition, what, timeout=6):
        deadline = monotonic() + timeout
        while not condition():
            if self.app and self.app.poll() is not None:
                self.fail(f'HDB exited: {self.app_log.read_text()}')
            if monotonic() >= deadline:
                self.fail(f'timeout: {what}; events: {self.events}; broker: {self.log.read_text()[-1200:]}')
            self.assertEqual(self.client.loop(timeout=0.03), mqtt.MQTT_ERR_SUCCESS)

    def publish(self, topic, value, retain=False):
        msg = self.client.publish(topic, value, qos=1, retain=retain)
        self.until(msg.is_published, f'PUBACK for {topic}')

    def snapshot(self):
        # Mosquitto queues the retained replay before this subsequent live message.
        self.retained = {}
        self.barrier = False
        self.snapshots += 1
        self.client.subscribe('display/#', qos=1)
        self.publish('display/barrier', 'end')
        self.until(lambda: self.barrier, 'retained replay')
        return self.retained

    def connected(self):
        if self.snapshot().get(STATUS) != 'online':
            self.until(lambda: 'online' in self.events[STATUS], 'online availability', timeout=15)
        self.until(lambda: 'sensor/air (QoS 2)' in self.log.read_text() and
                   'sensor/water (QoS 2)' in self.log.read_text(), 'exact subscriptions', timeout=15)

    def start(self, expiry='3s'):
        self.publish(WIND, '{"obsolete":1}', retain=True)
        self.publish(TEMPS, '{"obsolete":1}', retain=True)
        self.assertEqual(self.snapshot(), {WIND: {'obsolete': 1}, TEMPS: {'obsolete': 1}})
        (self.root / 'display.yaml').write_text(config(self.port, self.push, expiry))
        self.app = self.launch([Path(self.binary).resolve(), 'run', '--config', 'display.yaml'], self.app_log)
        self.connected()
        self.until(lambda: all(None in self.events[t] for t in (WIND, TEMPS)), 'startup clears')
        self.assertEqual(self.snapshot(), {STATUS: 'online'})

    def wind(self, key, speed, gust, direction):
        body = f'PASSKEY={key}&windspeedmph={speed}&windgustmph={gust}&winddir={direction}'
        client = HTTPConnection(HOST, self.push, timeout=2)
        try:
            client.request('POST', '/data/report/', body, {'Content-Type': 'application/x-www-form-urlencoded'})
            self.assertEqual(client.getresponse().status, 204)
        finally:
            client.close()

    def shutdown(self):
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=6), 0, self.app_log.read_text())
        self.app = None
        self.assertEqual(self.snapshot(), {STATUS: 'offline'})
        # The observer accounts for every wildcard. HDB never consumes its state.
        filters = re.findall(r'\t(\S+) \(QoS \d\)', self.log.read_text())
        self.assertCountEqual(filters, ['sensor/air', 'sensor/water'] + ['display/#'] * self.snapshots)

    def test_documented_display_contract(self):
        # Exercise the actual example with only endpoints and tick interval changed.
        text = (Path(__file__).parent / 'fixtures' / 'display.yaml').read_text()
        text = text.replace('127.0.0.1:8081', f'{HOST}:{self.push}')
        text = text.replace('mqttHost: 127.0.0.1', f'mqttHost: {HOST}\n    mqttPort: {self.port}')
        text = text.replace("cron: '0 * * * * *'", "cron: '* * * * * *'")
        self.publish('sensor/air', '99', retain=True)
        self.snapshot()
        (self.root / 'display.yaml').write_text(text)
        self.app = self.launch([Path(self.binary).resolve(), 'run', '--config', 'display.yaml'], self.app_log)
        self.until(lambda: 'online' in self.events[STATUS] and
                   'sensor/air (QoS 0)' in self.log.read_text() and
                   'sensor/water (QoS 0)' in self.log.read_text(), 'fixture subscriptions')
        self.publish('sensor/water', '4.75')
        self.until(lambda: {'water_c': 4.8} in self.events[TEMPS], 'one fresh thermometer')
        self.publish('sensor/air', '-2.5')
        self.wind('synthetic-only', 10, 12, 270)
        self.until(lambda: {'air_c': -2.5, 'water_c': 4.8} in self.events[TEMPS], 'both fresh thermometers')
        self.until(lambda: {'speed_kn': 9, 'gust_kn': 10, 'direction': 'W'} in self.events[WIND], 'fixture wind')
        self.shutdown()

    def test_feedback_rejected_before_connection(self):
        base = config(self.port, self.push, '3s')
        for topic in (WIND, TEMPS, STATUS, 'display/+', 'display/#', '#',
                      '$share/test/display/#', '$share/test/display/wind',
                      '$share/test/display/availability', '$queue/display/+'):
            with self.subTest(topic=topic):
                f = self.root / 'overlap.yaml'
                f.write_text(base.replace('[sensor/air]', f'["{topic}"]'))
                p = subprocess.run([Path(self.binary).resolve(), 'validate', '--config', f],
                                   cwd=self.root, capture_output=True, timeout=3)
                self.assertEqual(p.returncode, 1)
                self.assertIn(b'matches a local subscription', p.stderr + p.stdout)

    def test_same_endpoint_with_different_spellings(self):
        base = config(self.port, self.push, '3s')
        for left, right in [('::1', '0:0:0:0:0:0:0:1'), ('::ffff:7f00:1', '127.0.0.1'),
                            ('broker.example.invalid.', 'BROKER.example.invalid')]:
            with self.subTest(left=left, right=right):
                f = self.root / 'overlap.yaml'
                text = base.replace('[sensor/air]', '["$share/test/display/#"]')
                text = text.replace(f'mqttHost: {HOST}', f'mqttHost: "{left}"', 1)
                f.write_text(text.replace(f'mqttHost: {HOST}', f'mqttHost: "{right}"'))
                p = subprocess.run([Path(self.binary).resolve(), 'validate', '--config', f],
                                   cwd=self.root, capture_output=True, timeout=3)
                self.assertEqual(p.returncode, 1)
                self.assertIn(b'matches a local subscription', p.stderr + p.stdout)

    def test_invalid_state_contracts(self):
        base = config(self.port, self.push, '3s')
        for old, new in [(STATUS, WIND), (WIND, 'display/+'), (WIND, TEMPS),
                         ('qos: 1', 'qos: 0'), ('retain: true', 'retain: false'),
                         ('display.speed', 'thermometers.air'), ('display.dir', 'display.none')]:
            with self.subTest(input=new):
                f = self.root / 'invalid.yaml'
                self.assertIn(old, base)
                f.write_text(base.replace(old, new))
                p = subprocess.run([Path(self.binary).resolve(), 'validate', '--config', f],
                                   cwd=self.root, capture_output=True, timeout=3)
                self.assertEqual(p.returncode, 1)

    def test_wind(self):
        self.start()
        self.wind('westKey', 100, 110, 180)
        self.wind('extraKey', 120, 130, 180)  # Superset of the selected labels.
        self.wind('eastKey', 1, 12, 310)
        calm = {'speed_kn': 1, 'gust_kn': 10}
        self.until(lambda: calm in self.events[WIND], 'direction omitted below one knot')
        sent = monotonic()
        self.wind('eastKey', 3, 4, 40)
        # Mean 2 mph; max 12 mph. Vectors 90° apart, weighted 1:3, give
        # 310° + atan(3) ≈ 21.6° (NNE), not the last (NE) or unweighted (N).
        windy = {'speed_kn': 2, 'gust_kn': 10, 'direction': 'NNE'}
        self.until(lambda: windy in self.events[WIND], 'weighted wind')
        self.assertEqual(self.snapshot(), {STATUS: 'online', WIND: windy})
        self.until(lambda: self.events[WIND][-1] is None, 'expired wind')
        self.assertGreaterEqual(monotonic() - sent, 3)
        self.assertEqual(self.events[WIND], [None, calm, windy, None])
        self.assertEqual(self.snapshot(), {STATUS: 'online'})
        self.shutdown()

    def test_temperatures(self):
        self.start()
        self.publish('sensor/water', '12')
        sent = monotonic()
        self.publish('sensor/water', '13.5')
        self.publish('sensor/air/extra', '90')
        # Cross at least one evaluation without the required air reading.
        end = monotonic() + 1.2
        self.until(lambda: monotonic() >= end, 'warmup tick')
        self.assertEqual(self.events[TEMPS], [None])
        self.publish('sensor/air', '-2.5')
        temps = {'air': -2.5, 'water': 13.5}
        self.until(lambda: temps in self.events[TEMPS], 'latest pair')
        self.assertEqual(self.snapshot(), {STATUS: 'online', TEMPS: temps})
        self.publish('sensor/air', '-2.5')
        self.until(lambda: self.events[TEMPS][-1] is None, 'water expiry despite fresh air')
        self.assertGreaterEqual(monotonic() - sent, 3)
        self.assertEqual(self.events[TEMPS], [None, temps, None])
        self.assertEqual(self.snapshot(), {STATUS: 'online'})
        self.publish('sensor/water', '13.5')
        self.publish('sensor/air', '-2.5')
        self.until(lambda: self.events[TEMPS][-1] == temps, 'same state after clear')
        self.shutdown()

    def test_last_will(self):
        self.start()
        stop(self.app)  # No opportunity to publish a graceful offline message.
        self.app = None
        self.until(lambda: 'offline' in self.events[STATUS], 'broker Last Will')
        self.assertEqual(self.snapshot(), {STATUS: 'offline'})

    def test_reconnect(self):
        self.start(expiry='30s')
        self.wind('eastKey', 10, 12, 270)
        wind = {'speed_kn': 9, 'gust_kn': 10, 'direction': 'W'}
        self.until(lambda: wind in self.events[WIND], 'fresh state')
        self.client.disconnect()
        self.mosquitto.terminate()
        self.mosquitto.wait(timeout=3)
        self.broker()  # No broker persistence and no new weather report.
        self.connected()
        self.until(lambda: self.snapshot().get(WIND) == wind, 'replayed fresh state')
        self.assertEqual(self.snapshot(), {STATUS: 'online', WIND: wind})
        self.shutdown()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Display.binary)
    Display.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
