"""Synthetic MQTT forwarding: python3 -B tests/forward.py [--binary PATH].

Requires Mosquitto with verbose logs, paho-mqtt and POSIX signals.
"""

import argparse
import json
import re
import socket
import subprocess
import tempfile
import unittest
from datetime import datetime
from pathlib import Path
from time import monotonic, sleep

import paho.mqtt.client as mqtt


HOST = '127.0.0.1'
KEY = 'ABCD0123' * 8
PACKETS = 'out/packets'
STATUS = 'out/status'
RAW = 'out/raw'


def body(**fields):
    # Deliberately noncanonical: parsing for validation must not rewrite payloads.
    return (json.dumps({'origin_id': KEY, 'origin': 'dach1', **fields}, indent=1) + '\n').encode()


def packet(**fields):
    return body(**{'type': 'PACKET', 'direction': 'rx', 'raw': 'abCD', **fields})


ONLINE = body(status='online', extra=42)


def config(local, remote, expiry='3s'):
    return f"""sources:
  - id: radio
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {local}
    subscribe:
      - topics: [in/packets]
        extract: MESSAGE
        message: packets
        retained: ignore
        qos: 0
        maxPayloadBytes: 8192
        validate: {{type: meshcorePacket, originId: '{KEY}'}}
      - topics: [in/status]
        extract: MESSAGE
        message: status
        retained: ignore
        qos: 0
        maxPayloadBytes: 8192
        validate: {{type: meshcoreStatus, originId: '{KEY}'}}
      - topics: [in/raw]
        extract: MESSAGE
        message: raw
        retained: ignore
        qos: 0
        maxPayloadBytes: 8192
outputs:
  - id: remote
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {remote}
    maxInFlight: 32
    lastWill:
      topic: {STATUS}
      qos: 1
      retain: true
      payload: {{origin_id: '{KEY}', origin: dach1, status: offline, timestamp: '$(NOW)'}}
    forward:
      - {{source: radio.packets, topic: {PACKETS}, qos: 1, retain: false, delivery: event}}
      - {{source: radio.status, topic: {STATUS}, qos: 1, retain: true, delivery: state, expireAfter: {expiry}, onExpire: lastWill}}
      - {{source: radio.raw, topic: {RAW}, qos: 1, retain: false, delivery: event}}
"""


def stop(process):
    if process.poll() is None:
        process.kill()
        process.wait(timeout=3)


class Forward(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.config = self.root / 'forward.yaml'
        self.app_log = self.root / 'app.log'
        self.app = None
        with socket.socket() as local, socket.socket() as remote:
            local.bind((HOST, 0))
            remote.bind((HOST, 0))
            self.local = local.getsockname()[1]
            self.remote = remote.getsockname()[1]

    def launch(self, argv, logfile):
        with logfile.open('wb') as log:
            process = subprocess.Popen(argv, cwd=self.root, stdout=log, stderr=log)
        self.addCleanup(stop, process)
        return process

    def broker(self, port):
        conf = self.root / f'{port}.conf'
        conf.write_text(f'listener {port} {HOST}\nallow_anonymous true\npersistence false\n')
        log = conf.with_suffix('.log')
        process = self.launch(['mosquitto', '-c', conf, '-v'], log)
        end = monotonic() + 5
        while ' running' not in log.read_text():
            if process.poll() is not None or monotonic() >= end:
                self.fail(log.read_text())
            sleep(0.01)
        return process, log

    def observe(self):
        self.destination, self.remote_log = self.broker(self.remote)
        self.events = {PACKETS: [], STATUS: [], RAW: []}
        self.snapshots = 0
        self.observer = mqtt.Client(client_id='observer', protocol=mqtt.MQTTv311)
        self.observer.on_message = self.receive
        self.observer.connect(HOST, self.remote)
        self.addCleanup(self.observer.disconnect)
        self.snapshot()

    def receive(self, client, userdata, msg):
        self.assertEqual(msg.qos, 1)
        if msg.topic == 'out/barrier':
            self.barrier = True
        elif msg.retain:
            self.retained[msg.topic] = msg.payload
        else:
            self.events[msg.topic].append(msg.payload)

    def until(self, condition, what, timeout=8):
        end = monotonic() + timeout
        while not condition():
            if self.app and self.app.poll() is not None:
                self.fail(f'HDB exited: {self.app_log.read_text()}')
            if monotonic() >= end:
                self.fail(f'timeout: {what}; {self.events!r}; {self.remote_log.read_text()[-1200:]}')
            self.assertEqual(self.observer.loop(timeout=0.03), mqtt.MQTT_ERR_SUCCESS)

    def snapshot(self):
        # Mosquitto queues the retained replay before the subsequent live barrier.
        self.snapshots += 1
        self.retained = {}
        self.barrier = False
        # Request QoS 2 so a wrong QoS 2 publication cannot look like QoS 1.
        self.observer.subscribe('out/#', qos=2)
        self.observer.publish('out/barrier', 'end', qos=1)
        self.until(lambda: self.barrier, 'retained replay')
        return self.retained

    def send(self, topic, payload, retain=False):
        result = self.publisher.publish('in/' + topic, payload, qos=1, retain=retain)
        result.wait_for_publish(timeout=3)
        self.assertTrue(result.is_published())

    def check_filters(self):
        pattern = r'\t(\S+) \(QoS (\d)\)'
        self.assertCountEqual(re.findall(pattern, self.local_log.read_text()),
                              [('in/packets', '0'), ('in/status', '0'), ('in/raw', '0')])
        self.assertEqual(re.findall(pattern, self.remote_log.read_text()),
                         [('out/#', '2')] * self.snapshots)

    def start(self, expiry='3s'):
        _, self.local_log = self.broker(self.local)
        self.publisher = mqtt.Client(client_id='publisher', protocol=mqtt.MQTTv311)
        self.publisher.connect(HOST, self.local)
        self.publisher.loop_start()
        self.addCleanup(self.publisher.loop_stop)
        self.addCleanup(self.publisher.disconnect)
        self.send('packets', packet(raw='dead'), retain=True)
        self.send('status', body(status='online', stored=True), retain=True)
        self.send('raw', b'stored', retain=True)
        self.observe()
        self.config.write_text(config(self.local, self.remote, expiry))
        self.app = self.launch([Path(self.binary).resolve(), 'run', '--config', self.config], self.app_log)
        self.until(lambda: self.local_log.read_text().count('(QoS ') >= 3 and
                   self.remote_log.read_text().count('Sending CONNACK') >= 2, 'two sessions')
        self.check_filters()
        self.send('raw', b'ready')
        self.until(lambda: b'ready' in self.events[RAW], 'first live event')
        self.assertEqual(self.events[RAW], [b'ready'])
        self.events[RAW].clear()
        self.assertEqual(self.events[PACKETS], [])
        for value in self.events[STATUS]:
            self.check_offline(value)
        self.events[STATUS].clear()

    def check_offline(self, value):
        decoded = json.loads(value)
        timestamp = decoded.pop('timestamp')
        self.assertRegex(timestamp, r'^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z$')
        datetime.strptime(timestamp, '%Y-%m-%dT%H:%M:%S.%fZ')
        self.assertEqual(decoded, {'origin_id': KEY, 'origin': 'dach1', 'status': 'offline'})

    def expect_status(self, payload):
        self.send('status', payload)
        self.until(lambda: payload in self.events[STATUS], 'live status')
        self.assertEqual(self.snapshot(), {STATUS: payload})

    def expect_offline(self):
        self.until(lambda: len(self.events[STATUS]) >= 2, 'offline')
        value = self.events[STATUS][-1]
        self.check_offline(value)
        self.assertEqual(self.snapshot(), {STATUS: value})
        self.assertEqual(self.events[STATUS], [ONLINE, value])

    def test_exact_payloads_and_validation(self):
        self.start()
        self.send('packets/extra', packet())
        for invalid in [b'\xff', b'{', b'[]', packet(origin_id=KEY.lower()), packet(origin=1),
                        packet(type='OTHER'), packet(raw='ab'), packet(raw='abcde'), packet(raw='abcdgg'),
                        packet(raw='ff' * 256), packet(direction='RX'), packet(direction='tx'),
                        packet(direction='tx', packet_type=3), packet().ljust(8193)]:
            self.send('packets', invalid)
        valid = [packet(), packet(), packet(packet_type=3, raw='FF' * 255),
                 packet(direction='tx', packet_type=4), packet(direction='tx', packet_type='4').ljust(8192)]
        for payload in valid:
            self.send('packets', payload)
        self.send('raw', b'x' * 8193)
        binary = b'\x00\xff\n' * 2
        self.send('raw', binary, retain=True)  # Live RETAIN-clear delivery is not a replay.
        self.until(lambda: valid[-1] in self.events[PACKETS] and binary in self.events[RAW], 'valid events')
        self.assertEqual(self.events[PACKETS], valid)
        self.assertEqual(self.events[RAW], [binary])
        self.assertEqual(self.events[STATUS], [])
        self.expect_status(body(status='offline', detail='source'))
        self.check_filters()

    def test_timeout_and_invalid_status(self):
        self.start()
        sent = monotonic()
        self.expect_status(ONLINE)
        for invalid in [body(status='starting'), body(status='online', origin=None),
                        body(status='online', origin_id='F' * 64), b'not JSON', ONLINE.ljust(8193)]:
            self.send('status', invalid)
        self.expect_offline()
        self.assertGreaterEqual(monotonic() - sent, 3)

    def test_device_will_is_forwarded_without_becoming_the_connection_will(self):
        self.start(expiry='150s')
        device = mqtt.Client(client_id='synthetic-radio', protocol=mqtt.MQTTv311)
        radio_will = body(status='offline', detail='lost radio')
        device.will_set('in/status', radio_will, qos=1, retain=True)
        device.connect(HOST, self.local)
        self.addCleanup(device.disconnect)
        device.loop_start()
        self.addCleanup(device.loop_stop)
        device.publish('in/status', ONLINE, qos=1).wait_for_publish(timeout=3)
        self.until(lambda: ONLINE in self.events[STATUS], 'radio online')
        # A transport close without DISCONNECT makes Mosquitto issue the device Will.
        device.socket().shutdown(socket.SHUT_RDWR)
        device.loop_stop()
        self.until(lambda: radio_will in self.events[STATUS], 'local device Will')
        self.assertEqual(self.snapshot(), {STATUS: radio_will})
        stop(self.app)
        self.app = None
        self.until(lambda: self.events[STATUS][-1] != radio_will, 'separate uplink Will')
        self.check_offline(self.snapshot()[STATUS])

    def test_broker_will(self):
        self.start()
        self.expect_status(ONLINE)
        stop(self.app)
        self.app = None
        self.expect_offline()

    def test_graceful_shutdown(self):
        self.start()
        self.expect_status(ONLINE)
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=6), 0, self.app_log.read_text())
        self.app = None
        self.expect_offline()
        # A dropped socket would also trigger the will, but not a DISCONNECT.
        self.assertIn('Received DISCONNECT from', self.remote_log.read_text())
        self.check_filters()

    def disconnect_remote(self):
        self.check_filters()
        self.observer.disconnect()
        self.destination.terminate()
        self.destination.wait(timeout=3)

    def test_expired_during_outage(self):
        self.start()
        self.expect_status(ONLINE)
        self.disconnect_remote()
        sleep(3.1)  # Cross expireAfter without any destination broker.
        self.observe()
        self.until(lambda: self.remote_log.read_text().count('Sending CONNACK') >= 2,
                   'remote reconnect', timeout=15)
        self.send('raw', b'live')
        self.until(lambda: b'live' in self.events[RAW], 'post-reconnect')
        for value in self.events[STATUS] + list(self.snapshot().values()):
            self.check_offline(value)
        self.check_filters()

    def test_remote_restart(self):
        self.start(expiry='30s')
        self.expect_status(ONLINE)
        self.disconnect_remote()
        self.send('packets', packet(raw='dead'))
        self.send('raw', b'lost')
        self.observe()
        self.until(lambda: re.search(r"Received PUBLISH .*'out/status'", self.remote_log.read_text()),
                   'fresh state replay', timeout=15)
        self.assertEqual(self.snapshot(), {STATUS: ONLINE})
        self.send('packets', packet())
        self.send('raw', b'live')
        self.until(lambda: b'live' in self.events[RAW] and packet() in self.events[PACKETS], 'post-reconnect')
        self.assertEqual(self.events[PACKETS], [packet()])
        self.assertEqual(self.events[RAW], [b'live'])
        # Broker logs include any events sent before the observer could resubscribe.
        for topic in (PACKETS, RAW):
            self.assertEqual(len(re.findall(rf"Received PUBLISH .*'{topic}'", self.remote_log.read_text())), 1)
        self.check_filters()

    def test_feedback_rejected_on_same_endpoint_only(self):
        for topic in (PACKETS, STATUS, RAW):
            for port in (self.local, self.remote):
                with self.subTest(topic=topic, port=port):
                    self.config.write_text(config(self.local, port).replace('[in/raw]', f'[{topic}]'))
                    result = subprocess.run([Path(self.binary).resolve(), 'validate', '--config', self.config],
                                            cwd=self.root, capture_output=True, timeout=3)
                    self.assertEqual(result.returncode, int(port == self.local), result.stderr + result.stdout)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Forward.binary)
    Forward.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
