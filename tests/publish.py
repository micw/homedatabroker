"""Loopback Mosquitto → HDB → MQTT wire peer: python3 -B tests/publish.py [--binary PATH]."""

import argparse
import select
import signal
import socket
import subprocess
import tempfile
import unittest
from pathlib import Path
from time import sleep

import solar


CONNECTED = 'hdb_output_connected{output="0"}'


def count(result):
    return f'hdb_output_measurements_total{{output="0",result="{result}"}}'


def config(source, sink):
    return f"""sources:
  - id: src
    type: mqtt
    mqttHost: {solar.HOST}
    mqttPort: {source}
    subscribe:
      - topics: [solar/+]
        metric: $(TOPIC:2)
outputs:
  - id: sink
    type: mqtt
    mqttHost: {solar.HOST}
    mqttPort: {sink}
    maxAge: 2s
    metrics:
      - {{source: src.x, topic: out/x}}
      - {{source: src.y, topic: out/y}}
"""


class Publish(unittest.TestCase):
    binary = solar.Solar.binary

    def test_bad_topic(self):
        text = config(1883, 1884).replace('out/x', 'out/+').replace(
            '    maxAge: 2s', '    mqttUsername: synthetic-user\n    mqttPassword: synthetic-secret')
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / 'invalid.yaml'
            path.write_text(text)
            result = subprocess.run([self.binary, 'validate', '--config', path],
                                    capture_output=True, text=True, timeout=4)
        self.assertEqual(result.returncode, 1)
        diagnostics = result.stdout + result.stderr
        self.assertIn('outputs[0].metrics[0].topic', diagnostics)
        self.assertNotIn('synthetic-user', diagnostics)
        self.assertNotIn('synthetic-secret', diagnostics)

    def expect(self, series, value):
        self.loop.until(lambda: self.loop.scrape()[series] == value, f'{series} = {value}')

    def connect(self):
        pair = self.connect_without_metrics()
        self.expect(CONNECTED, 0)
        return pair

    def connect_without_metrics(self):
        peer, _ = self.listener.accept()
        self.addCleanup(peer.close)
        peer.settimeout(4)
        stream = peer.makefile('rb')
        self.addCleanup(stream.close)
        # All packets in this fixture have a one-byte Remaining Length.
        self.assertEqual(stream.read(1), b'\x10')
        size = stream.read(1)[0]
        self.assertLess(size, 128)
        body = stream.read(size)
        self.assertTrue(body.startswith(b'\x00\x04MQTT\x04\x02'))  # v3.1.1, clean session
        return peer, stream

    def accept(self, peer):
        peer.sendall(b'\x20\x02\x00\x00')  # CONNACK
        self.expect(CONNECTED, 1)

    def publication(self, stream):
        # A live subscriber cannot tell whether the publisher requested retention.
        # Inspect the original header: DUP=0, QoS=0, RETAIN=0, no packet ID.
        self.assertEqual(stream.read(1), b'\x30')
        size = stream.read(1)[0]
        self.assertLess(size, 128)
        return stream.read(size)

    def start_loop(self, configure):
        # Reserve the sink first so it cannot reuse a released probe or input port.
        self.listener = socket.socket()
        self.addCleanup(self.listener.close)
        self.listener.bind((solar.HOST, 0))
        self.listener.settimeout(15)
        loop = self.loop = solar.Solar()
        self.addCleanup(loop.doCleanups)
        loop.setUp()
        loop.yaml.write_text(configure(loop.port, self.listener.getsockname()[1]))
        loop.mosquitto()
        loop.app_log = loop.root / 'app.log'
        loop.app = loop.launch([
            str(Path(self.binary).resolve()), 'run', '--config', loop.yaml,
            '--health-listen', f'{solar.HOST}:{loop.health}',
        ], loop.app_log)
        loop.until(lambda: 'solar/+ (QoS 2)' in loop.log.read_text(), 'input subscription')
        loop.healthy()
        return loop

    def test_strict_sum_invalidation_prevents_replay(self):
        from http.client import HTTPConnection

        def chained(source, sink):
            return config(source, sink).replace('outputs:', '''  - id: agg
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - id: power
        aggregation: sum
        requireAllInputs: true
        expireInputsAfter: 2s
        inputMetrics: [src.x, src.x]
outputs:''').replace('src.x, topic:', 'agg.power, topic:').replace('maxAge: 2s', 'maxAge: 30s')

        loop = self.start_loop(chained)

        def queued(n):
            client = HTTPConnection(solar.HOST, loop.health, timeout=1)
            try:
                client.request('GET', '/metrics')
                return f'hdb_output_queue_batches{{output="0"}} {n}' in client.getresponse().read().decode().splitlines()
            finally:
                client.close()

        loop.publish('x', '11.25')
        loop.until(lambda: queued(1), 'pending valid sum')
        loop.until(lambda: queued(0), 'unavailable sum clears pending publication')
        loop.publish('y', '3')
        loop.until(lambda: queued(1), 'pending independent publication')
        self.listener.listen()
        peer, stream = self.connect_without_metrics()
        peer.sendall(b'\x20\x02\x00\x00')
        self.assertEqual(self.publication(stream), b'\x00\x05out/y3')
        loop.publish('x', '2.75')
        self.assertEqual(self.publication(stream), b'\x00\x05out/x5.50')
        loop.app.terminate()
        self.assertEqual(loop.app.wait(timeout=4), 0)

    def test_recovery(self):
        loop = self.start_loop(config)
        self.expect(CONNECTED, 0)
        # Keep the destination port bound but not listening across the TTL.
        loop.publish('x', '99')
        self.expect('hdb_source_measurements_total{source="0"}', 1)
        sleep(2.1)
        self.listener.listen()
        peer, stream = self.connect()
        self.accept(peer)
        self.expect(count('expired'), 1)
        loop.publish('y', '9007199254740993.12500')
        self.assertEqual(self.publication(stream), b'\x00\x05out/y9007199254740993.12500')
        self.expect(count('accepted'), 1)
        stream.close()
        peer.close()
        self.expect(CONNECTED, 0)

        # Hold the new CONNACK until independent input has replaced x, not y.
        peer, stream = self.connect()
        loop.publish('x', '1')
        loop.publish('y', '0.000')
        loop.publish('x', '-1.2300e-2')
        self.expect(count('superseded'), 1)
        self.expect(count('accepted'), 1)
        loop.healthy()
        self.accept(peer)
        self.assertCountEqual([self.publication(stream) for _ in range(2)], [
            b'\x00\x05out/x-0.012300', b'\x00\x05out/y0.000',
        ])
        self.expect(count('accepted'), 3)
        self.expect(count('expired'), 1)
        loop.app.terminate()
        self.assertEqual(loop.app.wait(timeout=4), 0)
        self.assertIn(stream.read(), (b'', b'\xe0\x00'))  # EOF or DISCONNECT, no replay
        self.assertFalse(select.select([self.listener], [], [], 0)[0], 'extra output connection')


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, solar.cancel)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Publish.binary)
    Publish.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
