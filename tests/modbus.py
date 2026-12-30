"""Synthetic loopback Modbus → console: python3 -B tests/modbus.py [--binary PATH]."""

import argparse
import socket
import subprocess
import tempfile
import unittest
from http.client import HTTPConnection
from pathlib import Path
from struct import pack, unpack
from time import monotonic, sleep


HOST = '127.0.0.1'


def config(transport, port):
    return f"""sources:
  - id: main
    type: modbus-{transport}
    connection: {{host: {HOST}, port: {port}}}
    unitId: 7
    cron: '* * * * * *'
    metrics:
      - {{id: power, type: input, format: int16, register: 100, scale: -1, unit: W}}
      - {{id: balance, type: input, format: int32, register: 40, scale: -1, unit: W}}
      - {{id: peak, type: input, format: uint16, register: 42, scale: -1, unit: W}}
  - id: other
    type: modbus-{transport}
    connection: {{host: {HOST}, port: {port}}}
    unitId: 23
    cron: '* * * * * *'
    metrics:
      - {{id: power, type: input, format: uint32, register: 100, scale: -1, unit: W}}
outputs:
  - id: sink
    type: console
    metrics:
      - source: main.power
      - source: main.balance
      - source: main.peak
      - source: other.power
"""


def frame(transaction, unit, pdu):
    return pack('>HHHB', transaction, 0, len(pdu) + 1, unit) + pdu


def read_request(stream):
    request = bytearray()
    while len(request) < 12:
        part = stream.recv(12 - len(request))
        if not part:
            raise AssertionError(f'unexpected TCP disconnect after {request.hex()}')
        request.extend(part)
    return request


class Modbus(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def test_tcp(self):
        self.exercise('tcp')

    def test_udp(self):
        self.exercise('udp')

    def start(self, transport, port):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / 'config.yaml').write_text(config(transport, port))
        self.console = root / 'stdout'
        self.log = root / 'stderr'
        with socket.socket() as probe:
            probe.bind((HOST, 0))
            self.health = probe.getsockname()[1]
        with self.console.open('wb') as out, self.log.open('wb') as err:
            self.app = subprocess.Popen([
                Path(self.binary).resolve(), 'run', '--config', 'config.yaml',
                '--health-listen', f'{HOST}:{self.health}',
            ], cwd=root, stdout=out, stderr=err)
        self.addCleanup(self.stop)

    def stop(self):
        if self.app.poll() is None:
            self.app.kill()
            self.app.wait(timeout=3)

    def healthy(self):
        for path in ('/health/live', '/health/ready'):
            client = HTTPConnection(HOST, self.health, timeout=2)
            try:
                client.request('GET', path)
                self.assertEqual(client.getresponse().status, 200, path)
            finally:
                client.close()

    def metrics(self):
        client = HTTPConnection(HOST, self.health, timeout=2)
        try:
            client.request('GET', '/metrics')
            response = client.getresponse()
            self.assertEqual(response.status, 200)
            return response.read().decode().splitlines()
        finally:
            client.close()

    def test_partial_tcp_reply_times_out_and_next_unit_recovers(self):
        with socket.socket() as peer:
            peer.bind((HOST, 0))
            peer.listen()
            peer.settimeout(8)
            self.start('tcp', peer.getsockname()[1])
            with peer.accept()[0] as first:
                first.settimeout(6)
                request = read_request(first)
                tid, _, _, unit, _, _, _ = unpack('>HHHBBHH', request)
                self.assertEqual(unit, 7)
                # Correct header, missing body. No speculative zero or partial value.
                first.sendall(frame(tid, unit, b'\x04\x02\x00\x01')[:6])
                self.healthy()
                self.assertEqual(first.recv(1), b'')
            with peer.accept()[0] as second:
                second.settimeout(6)
                tid, _, _, unit, _, _, _ = unpack('>HHHBBHH', read_request(second))
                self.assertEqual(unit, 23)
                second.sendall(frame(tid, unit, b'\x04\x04\x00\x00\x00\x0f'))
                read_request(second)  # Barrier: the previous reading was dispatched.
                self.healthy()
                self.assertIn('hdb_source_errors_total{source="0",reason="poll"} 1', self.metrics())
                self.app.terminate()
                self.assertEqual(self.app.wait(timeout=5), 0)
        values = [line.partition(' ')[2] for line in self.console.read_text().splitlines()]
        self.assertEqual(values, ['other.power = 1.5 W'])

    def exercise(self, transport):
        tcp = transport == 'tcp'
        peer = socket.socket(type=socket.SOCK_STREAM if tcp else socket.SOCK_DGRAM)
        self.addCleanup(peer.close)
        peer.bind((HOST, 0))
        peer.settimeout(10)
        if tcp:
            peer.listen()
        self.start(transport, peer.getsockname()[1])

        stream = address = None
        expected = []
        register = 100
        exception = sibling = False
        completed = 0
        deadline = monotonic() + 25
        for attempt in range(100):
            self.assertLess(monotonic(), deadline, expected)
            try:
                if tcp:
                    if stream is None:
                        stream, _ = peer.accept()
                        self.addCleanup(stream.close)
                        stream.settimeout(8)
                    request = read_request(stream)
                    send = stream.sendall
                else:
                    request, sender = peer.recvfrom(65535)
                    if address is None:
                        address = sender
                    self.assertEqual(sender, address, 'expected a shared UDP socket')

                    def send(data):
                        peer.sendto(data, sender)
            except TimeoutError:
                self.fail(f'timed out waiting for poll: {expected}; {self.log.read_text()}')

            tid, protocol, length, unit, function, start, count = unpack('>HHHBBHH', request)
            self.assertEqual((protocol, length, function), (0, 6, 4))
            self.assertIn(unit, (7, 23))
            self.assertEqual((start, count), (100, 2) if unit == 23 else
                             (register, 2 if register == 40 else 1))
            if attempt == 0:
                # A plausible measurement belonging to a different transaction.
                send(frame(tid ^ 1, unit, bytes([4, count * 2]) + b'\x11\x22' * count))
                if tcp:
                    try:
                        self.assertEqual(stream.recv(1), b'', 'bad transaction must close TCP')
                    except ConnectionResetError:
                        # Rejecting the MBAP header leaves unread bytes, so TCP may send RST.
                        pass
                    stream.close()
                    stream = None
                    continue
                # UDP must ignore the stale datagram and accept the matching reply below.

            if completed >= 2:
                # Leave this read unanswered. All previous polls should reach the console.
                break
            if unit == 23:
                data = bytes.fromhex('fedcba98')
                expected.append('other.power = 427587855.2 W')
                sibling = exception
            elif register == 100:
                # Distinguish the partial poll from subsequent complete acquisitions.
                data = bytes.fromhex('8abc' if sibling else 'f123')
                expected.append('main.power = -3002.0 W' if sibling else 'main.power = -380.5 W')
                register = 40
            elif register == 40:
                if not sibling:
                    send(frame(tid, unit, b'\x84\x02'))  # Illegal data address.
                    exception = True
                    register = 100  # Skip peak, but keep the connection and other unit.
                    self.healthy()
                    continue
                data = bytes.fromhex('81234567')
                expected.append('main.balance = -212839490.5 W')
                register = 42
            else:
                data = bytes.fromhex('f123')
                expected.append('main.peak = 6173.1 W')
                register = 100
                completed += 1
            send(frame(tid, unit, bytes([4, len(data)]) + data))
        else:
            self.fail(f'no recovery: {expected}')

        end = monotonic() + 3
        while self.console.read_text().count('\n') < len(expected) and monotonic() < end:
            sleep(0.01)
        self.healthy()
        stats = self.metrics()
        self.assertIn(f'hdb_source_errors_total{{source="0",reason="poll"}} {2 if tcp else 1}', stats)
        self.assertIn('hdb_source_errors_total{source="1",reason="poll"} 0', stats)
        self.assertFalse(any(line.startswith('hdb_source_connected{') for line in stats))
        for index, name in enumerate(['main.', 'other.']):
            count = sum(x.startswith(name) for x in expected)
            self.assertIn(f'hdb_source_measurements_total{{source="{index}"}} {count}', stats)
        self.app.terminate()
        # The pending read has a 3 s deadline. Shutdown must cancel it immediately.
        self.assertEqual(self.app.wait(timeout=2), 0, self.log.read_text())
        # Strip timestamps; cross-source delivery order is not specified.
        actual = [line.partition(' ')[2] for line in self.console.read_text().splitlines()]
        self.assertCountEqual(actual, expected)
        self.assertEqual([x for x in actual if x.startswith('main.')],
                         [x for x in expected if x.startswith('main.')])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Modbus.binary)
    Modbus.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
