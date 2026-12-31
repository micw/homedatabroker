"""Synthetic Linux PTY → console: python3 -B tests/serial.py [--binary PATH]."""

import argparse
import os
import socket
import subprocess
import tempfile
import termios
import unittest
from http.client import HTTPConnection
from pathlib import Path
from time import monotonic, sleep

from sml import crc, frame, readings


HOST = '127.0.0.1'
CONNECTED = 'hdb_source_connected{source="0"}'
DECODE = 'hdb_source_errors_total{source="0",reason="decode"}'


def config(port, baud):
    return f"""sources:
  - id: meter
    type: sml-serial
    connection:
      port: '{port}'
{f'      baud: {baud}' if baud else ''}
outputs:
  - id: sink
    type: console
    metrics:
      - source: meter.powerTotal
      - source: meter.energyImportTotal
      - source: meter.1-0:200.7.3*255
"""


class Serial(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).absolute()
        self.port = self.root / 'meter'
        self.console = self.root / 'stdout'
        self.log = self.root / 'stderr'

    def start(self, baud=None):
        (self.root / 'config.yaml').write_text(config(self.port, baud))
        with socket.socket() as probe:
            probe.bind((HOST, 0))
            self.health = probe.getsockname()[1]
        with self.console.open('wb') as out, self.log.open('wb') as err:
            self.app = subprocess.Popen([
                Path(self.binary).resolve(), 'run', '--config', 'config.yaml',
                '--health-listen', f'{HOST}:{self.health}',
            ], cwd=self.root, stdout=out, stderr=err)
        self.addCleanup(self.stop)

    def stop(self):
        if self.app.poll() is None:
            self.app.kill()
            self.app.wait(timeout=3)

    def until(self, condition, description):
        deadline = monotonic() + 10
        while self.app.poll() is None and monotonic() < deadline:
            if condition():
                return
            sleep(0.02)
        self.fail(f'waiting for {description}: {self.log.read_text()} {self.console.read_text()}')

    def get(self, path):
        client = HTTPConnection(HOST, self.health, timeout=2)
        try:
            client.request('GET', path)
            response = client.getresponse()
            self.assertEqual(response.status, 200, path)
            return response.read().decode().splitlines()
        finally:
            client.close()

    def connected(self, state):
        line = f'{CONNECTED} {state}'

        def matches():
            try:
                return line in self.get('/metrics')
            except ConnectionRefusedError:  # Listener may still be starting.
                return False

        self.until(matches, line)
        self.get('/health/ready')

    def pair(self):
        master, slave = os.openpty()
        writer = os.fdopen(master, 'wb', buffering=0)
        self.addCleanup(writer.close)
        self.addCleanup(os.close, slave)
        # Don't let inherited PTY defaults satisfy the port settings check.
        attrs = termios.tcgetattr(slave)
        attrs[2] |= termios.CSTOPB
        attrs[4] = attrs[5] = termios.B38400
        termios.tcsetattr(slave, termios.TCSANOW, attrs)
        return writer, slave

    def check_open(self, slave):
        self.connected(1)
        _, _, flags, _, rx, tx, _ = termios.tcgetattr(slave)
        self.assertEqual((rx, tx), (termios.B9600, termios.B9600))
        self.assertEqual(flags & (termios.CSIZE | termios.PARENB | termios.CSTOPB), termios.CS8)

    def shutdown(self):
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=3), 0, self.log.read_text())

    def test_explicit_baud_idle_shutdown(self):
        _, slave = self.pair()
        self.port.symlink_to(os.ttyname(slave))
        self.start(baud=9600)
        self.check_open(slave)
        self.shutdown()

    def test_unaligned_truncation_does_not_swallow_following_frames(self):
        writer, slave = self.pair()
        self.port.symlink_to(os.ttyname(slave))
        self.start()
        self.check_open(slave)
        partial = frame(readings(999))
        offsets = [36, 37, 38, 39, len(partial) - 4]
        for offset in offsets:
            writer.write(partial[:offset] + frame(readings(111)) + frame(readings(222)))
        self.until(lambda: self.console.read_text().count('\n') >= 6 * len(offsets), 'realignment')
        self.shutdown()
        powers = [line.split(' = ')[1] for line in self.console.read_text().splitlines()
                  if 'meter.powerTotal' in line]
        self.assertEqual(powers, ['11.1 WATT', '22.2 WATT'] * len(offsets))

    def test_unaligned_empty_frame_inside_server_id(self):
        writer, slave = self.pair()
        self.port.symlink_to(os.ttyname(slave))
        self.start()
        self.check_open(slave)
        # SML escapes aligned words only. The unaligned marker in this
        # 17-byte octet string is data, not a second meter telegram.
        body = readings(111)[:-4].replace(b'\x0bfake-meter', b'\x81\x03X' + frame(b''))
        message = body + b'\x63' + crc(body) + b'\x00'
        pad = -len(message) % 4
        data = b'\x1b' * 4 + b'\x01' * 4 + message + bytes(pad) + b'\x1b' * 4 + bytes([26, pad])
        writer.write(data + crc(data))
        self.until(lambda: 'meter.powerTotal = 11.1 WATT' in self.console.read_text(), 'outer frame')
        self.assertIn(f'{DECODE} 0', self.get('/metrics'))
        self.shutdown()

    def test_first_complete_nonempty_frame_wins(self):
        writer, slave = self.pair()
        self.port.symlink_to(os.ttyname(slave))
        self.start()
        self.check_open(slave)
        # SER-NEST: a complete telegram embedded in an unaligned octet string.
        inner = frame(readings(999))
        self.assertEqual(len(inner), 112)  # two-byte TL below encodes 115 bytes
        body = readings(111)[:-4].replace(b'\x0bfake-meter', b'\x87\x03X' + inner)
        message = body + b'\x63' + crc(body) + b'\x00'
        pad = -len(message) % 4
        data = b'\x1b' * 4 + b'\x01' * 4 + message + bytes(pad) + b'\x1b' * 4 + bytes([26, pad])
        wire = data + crc(data)
        split = wire.index(inner) + len(inner)
        writer.write(wire[:split])
        self.until(lambda: 'meter.powerTotal = 99.9 WATT' in self.console.read_text(), 'inner frame')
        writer.write(wire[split:] + frame(readings(222)))
        self.until(lambda: 'meter.powerTotal = 22.2 WATT' in self.console.read_text(), 'next frame')
        self.shutdown()
        powers = [line.split(' = ')[1] for line in self.console.read_text().splitlines()
                  if 'meter.powerTotal' in line]
        self.assertEqual(powers, ['99.9 WATT', '22.2 WATT'])

    def test_stream_and_reconnect(self):
        self.start()
        self.connected(0)
        first, slave = self.pair()
        self.port.symlink_to(os.ttyname(slave))
        self.check_open(slave)

        # Observe delivery of the preceding frame before completing the split one.
        split = frame(readings(-125))
        first.write(frame(readings(111)) + split[:37])
        self.until(lambda: self.console.read_text().count('\n') >= 3, 'first frame')
        corrupt = bytearray(frame(readings(999)))
        corrupt[-1] ^= 1
        first.write(split[37:] + corrupt + frame(readings(222)) + frame(readings(333)))
        self.until(lambda: self.console.read_text().count('\n') >= 12, 'CRC recovery')
        self.assertIn(f'{DECODE} 1', self.get('/metrics'))

        # Allocate the new slave before hanging up so the device path must change.
        second, replacement = self.pair()
        self.assertEqual(self.port.resolve(), Path(os.ttyname(slave)))
        self.port.unlink()
        first.close()
        self.connected(0)
        self.port.symlink_to(os.ttyname(replacement))
        self.check_open(replacement)
        second.write(frame(readings(444)))
        self.until(lambda: self.console.read_text().count('\n') >= 15, 'replacement meter')
        self.shutdown()

        expected = []
        for power in ('11.1', '-12.5', '22.2', '33.3', '44.4'):
            expected.extend([
                f'meter.powerTotal = {power} WATT',
                'meter.energyImportTotal = 9007199254740993.0 WATT_HOUR',
                'meter.1-0:200.7.3*255 = 42 VOLT',
            ])
        actual = [line.partition(' ')[2] for line in self.console.read_text().splitlines()]
        self.assertEqual(actual, expected)
        self.assertNotIn('fake-meter', self.log.read_text())


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Serial.binary)
    Serial.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
