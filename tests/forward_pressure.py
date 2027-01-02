"""Loopback event pressure: python3 -B tests/forward_pressure.py [--binary PATH].

Requires Mosquitto and paho-mqtt. A scripted broker withholds PUBACK while a
second, real broker and its subscriber must keep receiving every event.
"""

import argparse
import socket
import unittest
from http.client import HTTPConnection
from pathlib import Path

import forward
from forward import HOST, RAW, mqtt


def config(source, slow, healthy):
    text = f"""sources:
  - id: sensor
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {source}
    subscribe:
      - topics: [in/raw]
        extract: MESSAGE
        message: raw
        qos: 0
        retained: ignore
outputs:
"""
    for name, port, limit in [('slow', slow, 2), ('healthy', healthy, 32)]:
        text += f"""  - id: {name}
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {port}
    maxInFlight: {limit}
    forward:
      - {{source: sensor.raw, topic: {RAW}, qos: 1, retain: false, delivery: event}}
"""
    return text


class Pressure(unittest.TestCase):
    binary = forward.Forward.binary

    def setUp(self):
        self.listener = socket.create_server((HOST, 0))
        self.addCleanup(self.listener.close)
        self.listener.settimeout(4)
        loop = self.loop = forward.Forward()
        self.addCleanup(loop.doCleanups)
        loop.setUp()
        loop.broker(loop.local)
        loop.observe()
        loop.publisher = mqtt.Client(client_id='publisher', protocol=mqtt.MQTTv311)
        loop.publisher.connect(HOST, loop.local)
        loop.publisher.loop_start()
        self.addCleanup(loop.publisher.loop_stop)
        self.addCleanup(loop.publisher.disconnect)
        with socket.socket() as probe:
            probe.bind((HOST, 0))
            self.health = probe.getsockname()[1]
        loop.config.write_text(config(loop.local, self.listener.getsockname()[1], loop.remote))
        loop.app = loop.launch([Path(self.binary).resolve(), 'run', '--config', loop.config,
                                '--health-listen', f'{HOST}:{self.health}'], loop.app_log)
        self.sent = []
        self.connect()

    def metrics(self):
        client = HTTPConnection(HOST, self.health, timeout=1)
        try:
            client.request('GET', '/metrics')
            response = client.getresponse()
            self.assertEqual(response.status, 200)
            samples = {}
            for line in response.read().decode().splitlines():
                if line and not line.startswith('#'):
                    key, value = line.split()
                    samples[key] = float(value)
            return samples
        finally:
            client.close()

    def packet(self, header):
        # All fixture packets have a single-byte Remaining Length.
        self.assertEqual(self.stream.read(1), bytes([header]))
        size = self.stream.read(1)[0]
        self.assertLess(size, 128)
        body = self.stream.read(size)
        self.assertEqual(len(body), size)
        return body

    def connect(self):
        self.peer, _ = self.listener.accept()
        self.addCleanup(self.peer.close)
        self.peer.settimeout(4)
        self.stream = self.peer.makefile('rb')
        self.addCleanup(self.stream.close)
        self.assertTrue(self.packet(0x10).startswith(b'\x00\x04MQTT\x04\x02'))  # clean session
        self.peer.sendall(b'\x20\x02\x00\x00')

        def ready():
            stats = self.metrics()
            return (stats['hdb_source_connected{source="0"}'] == 1 and
                    stats['hdb_output_connected{output="1"}'] == 1 and
                    stats['hdb_output_connected{output="0"}'] == 1)

        self.loop.until(ready, 'all sessions ready')

    def publication(self, expected):
        body = self.packet(0x32)  # QoS 1, DUP=0, RETAIN=0
        end = 2 + int.from_bytes(body[:2], 'big')
        self.assertEqual(body[2:end], RAW.encode())
        self.assertEqual(body[end + 2:], expected)
        packet_id = body[end:end + 2]
        self.assertNotEqual(packet_id, b'\x00\x00')
        return b'\x40\x02' + packet_id

    def send(self, *values):
        for value in values:
            self.loop.send('raw', value)
        self.sent.extend(values)
        self.loop.until(lambda: len(self.loop.events[RAW]) >= len(self.sent), 'healthy subscriber')
        self.assertEqual(self.loop.events[RAW], self.sent)
        key = 'hdb_output_measurements_total{output="1",result="accepted"}'
        self.loop.until(lambda: self.metrics()[key] == len(self.sent), 'healthy PUBACKs')

    def check_counts(self, accepted, dropped, pending=(), unknown=0):
        stats = self.metrics()
        self.assertEqual(stats['hdb_source_messages_total{source="0"}'], len(self.sent))
        self.assertEqual(stats['hdb_source_measurements_total{source="0"}'], 0)
        for i, ok, loss, queue, uncertain in [(0, accepted, dropped, pending, unknown),
                                              (1, len(self.sent), 0, (), 0)]:
            self.assertEqual(stats[f'hdb_output_queue_batches{{output="{i}"}}'], len(queue))
            self.assertEqual(stats[f'hdb_output_queue_bytes{{output="{i}"}}'], sum(map(len, queue)))
            self.assertEqual(stats[f'hdb_output_dropped_batches_total{{output="{i}"}}'], loss)
            for result, n in [('accepted', ok), ('dropped', loss), ('unknown', uncertain), ('unsent', 0)]:
                self.assertEqual(stats[f'hdb_output_measurements_total{{output="{i}",result="{result}"}}'], n)

    def test_isolated_pressure_and_recovery(self):
        first = b'\xff\x00\n'
        self.send(first, first)
        ack = self.publication(first)
        self.assertNotEqual(ack, self.publication(first))
        # Each burst fits B's window. Wait for B's acknowledgements between
        # bursts, never freeing either slot on A until all 128 have passed.
        for start in range(0, 128, 16):
            self.send(*(bytes([n, 0, 255]) for n in range(start, start + 16)))
            self.check_counts(0, start + 16, [first, first])

        self.peer.sendall(ack)
        self.loop.until(lambda: self.metrics()['hdb_output_queue_batches{output="0"}'] == 1,
                        'one slot released')
        self.send(b'fresh', b'overflow')
        self.publication(b'fresh')  # No backlog of dropped packets ahead of it.
        self.check_counts(1, 129, [first, b'fresh'])

        # Lose two outstanding PUBACKs. Hold back the next CONNACK until the
        # disconnected event is accounted for, regardless of reconnect jitter.
        self.stream.close()
        self.peer.close()
        self.loop.until(lambda: self.metrics()['hdb_output_connected{output="0"}'] == 0, 'disconnect')
        self.send(b'disconnected')
        self.check_counts(1, 130, unknown=2)
        self.connect()
        self.send(b'new-session')
        self.peer.sendall(self.publication(b'new-session'))
        self.loop.until(lambda: self.metrics()['hdb_output_queue_batches{output="0"}'] == 0, 'drain')
        self.check_counts(2, 130, unknown=2)
        self.loop.app.terminate()
        self.assertEqual(self.packet(0xe0), b'')  # DISCONNECT, no trailing replay
        self.assertEqual(self.loop.app.wait(timeout=4), 0, self.loop.app_log.read_text())


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Pressure.binary)
    Pressure.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
