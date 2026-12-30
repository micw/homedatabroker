"""Synthetic MQTT → HTTP loopback acceptance: python3 tests/sml.py [--binary PATH]."""

import argparse
import signal
import unittest
from pathlib import Path
from struct import pack
from time import time

import solar


def crc(data):
    """CRC-16/X-25, low octet first on the wire."""
    value = 0xffff
    for byte in data:
        value ^= byte
        for _ in range(8):
            value = (value >> 1) ^ (0x8408 if value & 1 else 0)
    return pack('<H', value ^ 0xffff)


def message(transaction, choice, body):
    header = pack('>9BI', 0x76, 0x02, transaction, 0x62, 0, 0x62, 0, 0x72, 0x65, choice)
    data = header + body
    return data + b'\x63' + crc(data) + b'\x00'


def readings(power):
    # GetListResponse: three seven-field entries, no status, time or signature.
    def entry(obis, unit, scale, value):
        return (b'\x77\x07' + bytes(obis) + b'\x01\x01\x62' + bytes([unit])
                + b'\x52' + pack('b', scale) + value + b'\x01')

    return message(1, 0x701, (
        b'\x77\x01\x0bfake-meter\x01\x01\x73'
        + entry((1, 0, 16, 7, 0, 255), 27, -1, pack('>Bi', 0x55, power))
        + entry((1, 0, 1, 8, 0, 255), 30, -1, pack('>BQ', 0x69, 90071992547409930))
        + entry((1, 0, 200, 7, 3, 255), 35, 0, b'\x62\x2a')
        + b'\x01\x01'
    ))


def frame(messages):
    escape = b'\x1b' * 4
    padding = -len(messages) % 4
    data = (escape + b'\x01' * 4 + messages.replace(escape, escape * 2)
            + bytes(padding) + escape + bytes([0x1a, padding]))
    return data + crc(data)


def config(port, http, extract):
    return f"""sources:
  - id: meter
    type: mqtt
    mqttHost: {solar.HOST}
    mqttPort: {port}
    subscribe:
      - topics: [test/grid]
        extract: {extract}
        metric: grid.$(SML:NAME)
        labels: {{obis: '$(SML:OBIS)'}}
outputs:
  - id: sink
    type: openmetrics
    url: http://{solar.HOST}:{http}{solar.MIRROR}
    batch: {{maxSamples: 1}}
    metrics:
      - source: meter.grid.powerTotal
        name: power
      - source: meter.grid.energyImportTotal
        name: energy
      - source: meter.grid.1-0:200.7.3*255
        name: other
"""


class Sml(unittest.TestCase):
    binary = solar.Solar.binary

    def test_binary(self):
        self.check_meter('SML')

    def test_hex(self):
        self.check_meter('SML_HEX')

    def check_meter(self, extract):
        loop = solar.Solar()
        self.addCleanup(loop.doCleanups)
        loop.setUp()
        loop.yaml.write_text(config(loop.port, loop.server.server_port, extract))
        loop.mosquitto()
        loop.app_log = loop.root / 'app.log'
        loop.app = loop.launch([
            str(Path(self.binary).resolve()), 'run', '--config', loop.yaml,
            '--health-listen', f'{solar.HOST}:{loop.health}',
        ], loop.app_log)
        loop.until(lambda: 'test/grid (QoS 2)' in loop.log.read_text(), 'SML subscription')

        def send(data):
            payload = data.hex().upper() if extract == 'SML_HEX' else data
            loop.publish('test/grid', payload, prefix='')

        close = message(2, 0x201, b'\x71\x01')
        invalid = frame(readings(-100) + close)
        send(invalid[:-1] + bytes([invalid[-1] ^ 1]))  # Transport CRC only.
        # A corrupt second message must suppress even the valid first one.
        bad_crc = close[:-2] + bytes([close[-2] ^ 1]) + close[-1:]
        send(frame(readings(-200) + bad_crc))
        send(frame(readings(-300) + close[:-1] + b'\xff'))  # Invalid end of message.
        if extract == 'SML_HEX':
            loop.publish('test/grid', invalid.hex() + 'z', prefix='')

        # A distinct valid reading on the same connection is the FIFO barrier.
        start = int(time())
        send(frame(readings(-125) + close))
        loop.until(lambda: loop.counts()[solar.MIRROR] > 0, 'SML delivery')
        loop.app.terminate()
        self.assertEqual(loop.app.wait(timeout=3), 0)
        self.assertEqual(loop.counts(), {solar.PRIMARY: 0, solar.MIRROR: 1})
        body = loop.server.posts[solar.MIRROR][0][2]
        stamp = int(body.split()[2])
        self.assertTrue(start <= stamp <= int(time()), stamp)
        self.assertEqual(body, (
            f'power{{obis="1-0:16.7.0*255"}} -12.5 {stamp}\n'
            f'energy{{obis="1-0:1.8.0*255"}} 9007199254740993.0 {stamp}\n'
            f'other{{obis="1-0:200.7.3*255"}} 42 {stamp}\n'
        ).encode())
        diagnostics = loop.app_log.read_text().lower()
        for marker in ('fake-meter', b'fake-meter'.hex(), 'test/grid'):
            self.assertNotIn(marker, diagnostics)


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, solar.cancel)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Sml.binary)
    Sml.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
