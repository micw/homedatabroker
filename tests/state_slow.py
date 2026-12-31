"""Loopback QoS 1 peer: python3 -B tests/state_slow.py [--binary PATH]."""

import argparse
import json
import socket
import subprocess
import tempfile
import unittest
from pathlib import Path
from time import sleep


def config(port):
    return f"""sources:
  - id: sensor
    type: dummy
    cron: '* * * * * *'
    metrics:
      - id: x
  - id: tick
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - {{id: x, aggregation: last, inputMetrics: [sensor.x]}}
outputs:
  - id: display
    type: mqtt
    mqttHost: 127.0.0.1
    mqttPort: {port}
    qos: 1
    retain: true
    publishOnChange: true
    availability: {{topic: status}}
    messages:
      - topic: data
        format: JSON
        fields:
          x: {{source: tick.x, required: true}}
"""


class SlowAck(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def packet(self, stream, header):
        # All packets in this fixture fit a one-byte Remaining Length.
        self.assertEqual(stream.read(1), bytes([header]))
        size = stream.read(1)[0]
        self.assertLess(size, 128)
        body = stream.read(size)
        self.assertEqual(len(body), size)
        return body

    def connect(self, listener):
        peer, _ = listener.accept()
        self.addCleanup(peer.close)
        peer.settimeout(5)
        stream = peer.makefile('rb')
        self.addCleanup(stream.close)
        self.packet(stream, 0x10)
        peer.sendall(b'\x20\x02\x00\x00')  # CONNACK
        return peer, stream

    def publication(self, stream):
        body = self.packet(stream, 0x33)  # retained QoS 1, DUP=0
        end = 2 + int.from_bytes(body[:2], 'big')
        topic, packet_id, payload = body[2:end], body[end:end + 2], body[end + 2:]
        self.assertIn(topic, (b'data', b'status'))
        self.assertEqual(len(packet_id), 2)
        self.assertNotEqual(packet_id, b'\x00\x00')
        return topic, payload, b'\x40\x02' + packet_id

    def test_online_does_not_require_a_quiet_tick(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        listener = socket.socket()
        self.addCleanup(listener.close)
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        listener.settimeout(8)
        path = Path(tmp.name) / 'slow.yaml'
        path.write_text(config(listener.getsockname()[1]))
        app = subprocess.Popen([self.binary, 'run', '--config', path])
        self.addCleanup(app.wait, timeout=5)
        self.addCleanup(app.kill)

        # Reconnect only once the scheduler has a nonempty snapshot, independent
        # of whether the dummy source or the aggregation ran first at startup.
        peer, stream = self.connect(listener)
        for _ in range(3):
            topic, payload, ack = self.publication(stream)
            peer.sendall(ack)
            if topic == b'data' and payload:
                break
        else:
            self.fail('no initial reading')
        stream.close()
        peer.close()

        peer, stream = self.connect(listener)
        readings = []
        for _ in range(3):
            topic, payload, ack = self.publication(stream)
            if topic == b'status':
                self.assertEqual(payload, b'online')
                self.assertTrue(readings, 'online before refresh')
                peer.sendall(ack)
                break
            readings.append(json.loads(payload)['x'])
            # Longer than two ticks, shorter than the five-second PUBACK timeout.
            # A publisher waiting for a quiet refresh pass would never go online.
            sleep(2.3)
            peer.sendall(ack)
        else:
            self.fail(f'online starved by continuous updates: {readings}')

        topic, payload, ack = self.publication(stream)
        self.assertEqual(topic, b'data')
        self.assertNotEqual(json.loads(payload)['x'], readings[-1])
        peer.sendall(ack)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=SlowAck.binary)
    SlowAck.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
