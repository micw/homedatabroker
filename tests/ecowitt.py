"""Synthetic loopback Ecowitt → OpenMetrics: python3 -B tests/ecowitt.py [--binary PATH]."""

import argparse
import socket
import subprocess
import tempfile
import threading
import unittest
from decimal import Decimal
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from time import monotonic, sleep


HOST = '127.0.0.1'
REPORT = '/data/report/'
FORM = 'application/x-www-form-urlencoded'
SAMPLE = 'PASSKEY=keyS&tempf=68&humidity=42'


def config(push, other, sink):
    return f"""sources:
  - id: garden
    type: ecowitt
    listen: '{HOST}:{push}'
    passkey: keyS
  - id: roof
    type: ecowitt
    listen: '{HOST}:{push}'
    path: /roof
    stations:
      - passkey: keyA
        labels: {{sensor: east}}
      - passkey: keyB
        labels: {{sensor: west}}
  - id: field
    type: ecowitt
    listen: '{HOST}:{other}'
    passkey: keyF
outputs:
  - id: sink
    type: openmetrics
    url: http://{HOST}:{sink}/import
    batch: {{flushInterval: 10s}}
    metrics:
      - source: garden.temp
        name: garden_temp
      - source: garden.humidity
      - source: roof.temp
      - source: roof.humidity
      - source: field.temp
        name: field_temp
      - source: field.humidity
        name: field_humidity
  - id: units
    type: console
    metrics:
      - source: garden.temp
      - source: garden.humidity
"""


class Collector(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.connection.settimeout(2)
        body = self.rfile.read(int(self.headers['Content-Length']))
        self.server.lines.extend(body.decode().splitlines())
        self.send_response(204)
        self.end_headers()


class Ecowitt(unittest.TestCase):
    binary = 'target/debug/homedatabroker'

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.yaml = self.root / 'config.yaml'
        self.sink = HTTPServer((HOST, 0), Collector)
        self.addCleanup(self.sink.server_close)
        self.sink.lines = []
        with socket.socket() as push, socket.socket() as other, socket.socket() as health:
            push.bind((HOST, 0))
            other.bind((HOST, 0))
            health.bind((HOST, 0))
            self.push = push.getsockname()[1]
            self.other = other.getsockname()[1]
            self.health = health.getsockname()[1]
        self.config = config(self.push, self.other, self.sink.server_port)

    def command(self, action):
        return [Path(self.binary).resolve(), action, '--config', self.yaml]

    def sanitized(self, text):
        for marker in ('keyS', 'keyA', 'keyB', 'keyF', 'unknownSecret', 'privatePayload'):
            self.assertNotIn(marker, text)

    def check_exit(self, action, code):
        result = subprocess.run(self.command(action), cwd=self.root, timeout=5,
                                capture_output=True, text=True)
        diagnostics = result.stdout + result.stderr
        self.sanitized(diagnostics)
        self.assertEqual(result.returncode, code, diagnostics)
        return diagnostics

    def test_validate_offline_and_bind_failure(self):
        with socket.socket() as occupied:
            occupied.bind((HOST, self.push))
            occupied.listen()
            self.yaml.write_text(self.config)
            self.check_exit('validate', 0)
            self.check_exit('run', 1)

    def test_duplicate_routes_passkeys_and_station_labels(self):
        for field, replacement in (('path: /roof', 'path: /data/report'),
                                   ('keyB', 'keyA'), ('sensor: west', 'sensor: east')):
            with self.subTest(field=field):
                self.yaml.write_text(self.config.replace(field, replacement))
                self.check_exit('validate', 1)

    def test_single_labeled_stations_and_rain_labels(self):
        single = self.config.replace('      - passkey: keyB\n        labels: {sensor: west}\n', '')
        single = single.replace('    passkey: keyF', '    stations: [{passkey: keyF, labels: {sensor: west}}]')
        self.yaml.write_text(single)
        self.check_exit('validate', 0)
        for field in ['inheritLabels: false', 'labels: {sensor: overwritten}']:
            self.yaml.write_text(single.replace('source: field.temp', 'source: field.temp\n        ' + field))
            self.check_exit('validate', 1)
        for labels in ['', 'labels: {unit: ""}', 'labels: {period: event}']:
            rain = f'- source: roof.dailyrain\n      - source: roof.eventrain\n        name: dailyrain\n        {labels}'
            self.yaml.write_text(self.config.replace('- source: roof.temp', rain))
            self.check_exit('validate', 0 if labels.endswith('event}') else 1)

    def test_two_outputs_same_destination_cannot_mix_rain_periods(self):
        config = self.config.replace('source: roof.temp', 'source: roof.dailyrain')
        for path, code in [('import', 1), ('other', 0)]:
            self.yaml.write_text(config + f'''  - id: alternate
    type: openmetrics
    url: http://{HOST}:{self.sink.server_port}/{path}
    metrics:
      - {{source: roof.eventrain, name: dailyrain}}
''')
            self.check_exit('validate', code)

    def test_unit_validation(self):
        for original, replacement in [
                ('passkey: keyS', 'passkey: keyS\n    unitSystem: unknownSecret'),
                ('source: roof.temp', 'source: roof.dailyrainin'),
                ('source: roof.temp', 'source: roof.dailyrain\n        labels: {unit: in}'),
                ('source: roof.temp', 'source: roof.rainrate\n        labels: {unit: mm}')]:
            self.yaml.write_text(self.config.replace(original, replacement))
            self.check_exit('validate', 1)

    def test_inconsistent_units_point_to_the_affected_rule(self):
        text = self.config.replace('source: roof.temp', 'source: roof.temp\n        labels: {unit: mm}')
        line = text[:text.index('source: roof.temp')].count('\n') + 1
        self.yaml.write_text(text)
        self.assertIn(f':{line}:9: outputs[0].metrics[2]', self.check_exit('validate', 1))

    def test_removed_inch_alias_is_rejected_on_every_output(self):
        for kind in ['console', 'mqtt', 'openmetrics']:
            with self.subTest(kind=kind):
                extra = {'mqtt': '    mqttHost: 127.0.0.1\n', 'openmetrics': '    url: http://127.0.0.1/import\n'}.get(kind, '')
                topic = ', topic: test/rain' if kind == 'mqtt' else ''
                config = self.config.split('outputs:')[0] + f'outputs:\n  - id: sink\n    type: {kind}\n{extra}    metrics:\n      - {{source: garden.dailyrainin{topic}}}\n'
                self.yaml.write_text(config)
                self.assertIn('outputs[0].metrics[0]', self.check_exit('validate', 1))
                self.yaml.write_text(config.replace('dailyrainin', 'dailyrain'))
                self.check_exit('validate', 0)

    def test_different_units_on_shared_listener(self):
        self.config = self.config.replace('    path: /roof', '    path: /roof\n    unitSystem: imperial')
        self.config = self.config.replace('      - source: roof.humidity',
            '      - source: roof.rainrate\n        labels: {unit: in/h}\n'
            '      - source: garden.rainrate\n        labels: {unit: mm/h}')
        self.start()
        for path, key in [(REPORT, 'keyS'), ('/roof', 'keyA'), ('/roof', 'keyB')]:
            self.request(self.push, path, 204, f'PASSKEY={key}&tempf=68&rainratein=0.1')
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=5), 0)
        self.assertCountEqual([(line.split()[0], Decimal(line.split()[1])) for line in self.sink.lines], [
            ('garden_temp', 20), ('rainrate{unit="mm/h"}', Decimal('2.54')),
            ('temp{sensor="east"}', 68), ('temp{sensor="west"}', 68),
            ('rainrate{sensor="east",unit="in/h"}', Decimal('0.1')),
            ('rainrate{sensor="west",unit="in/h"}', Decimal('0.1')),
        ])

    def test_station_identity_survives_projection(self):
        for change in ['inheritLabels: false', 'labels: {sensor: combined}']:
            self.yaml.write_text(self.config.replace('source: roof.temp', 'source: roof.temp\n        ' + change))
            self.check_exit('validate', 1)
        for output in ['type: console', f'type: mqtt\n    mqttHost: {HOST}']:
            route = 'source: roof.temp' + ('\n        topic: combined' if 'mqtt' in output else '')
            self.yaml.write_text(self.config.split('outputs:')[0] + f'outputs:\n  - id: combined\n    {output}\n    metrics:\n      - {route}\n')
            self.check_exit('validate', 1)

    def request(self, port, path, status, body=None, mime=FORM):
        client = HTTPConnection(HOST, port, timeout=2)
        try:
            if body is None:
                client.request('GET', path)
            else:
                client.request('POST', path, body, {'Content-Type': mime})
            response = client.getresponse()
            text = response.read().decode()
            self.sanitized(text)
            self.assertEqual(response.status, status, (path, text))
            return text
        finally:
            client.close()

    def stop(self):
        if self.app.poll() is None:
            self.app.kill()
            self.app.wait(timeout=3)

    def start(self):
        threading.Thread(target=self.sink.serve_forever, daemon=True).start()
        self.addCleanup(self.sink.shutdown)
        self.yaml.write_text(self.config)
        self.log = self.root / 'stderr'
        self.console = self.root / 'stdout'
        with self.log.open('wb') as err, self.console.open('wb') as out:
            self.app = subprocess.Popen(self.command('run') + [
                '--health-listen', f'{HOST}:{self.health}',
            ], cwd=self.root, stdout=out, stderr=err)
        self.addCleanup(self.stop)
        deadline = monotonic() + 5
        while self.app.poll() is None and monotonic() < deadline:
            try:
                self.request(self.health, '/health/ready', 200)
                return
            except ConnectionRefusedError:
                sleep(0.02)
        self.fail(f'not ready: {self.log.read_text()}')

    def counts(self, garden, roof):
        stats = self.request(self.health, '/metrics', 200).splitlines()
        for index, count in enumerate((garden, roof)):
            self.assertIn(f'hdb_source_measurements_total{{source="{index}"}} {count}', stats)

    def test_shared_listener(self):
        self.start()
        for path in ('/health/live', '/health/ready', '/healthcheck', '/metrics'):
            self.request(self.push, path, 404)
        self.request(self.push, REPORT, 405)
        self.request(self.push, '/other', 404, SAMPLE)
        self.request(self.push, REPORT, 415, SAMPLE, 'text/plain')
        oversized = (SAMPLE + '&pad=').ljust(16385, 'x')
        self.request(self.push, REPORT, 413, oversized)
        # http.client uses chunked transfer for an iterable with unknown length.
        self.request(self.push, REPORT, 413, [oversized[:8192].encode(), oversized[8192:].encode()])
        self.request(self.push, '/roof', 403, SAMPLE)
        self.request(self.other, REPORT, 403, SAMPLE)
        self.request(self.push, REPORT, 400, 'PASSKEY=keyS&tempf=privatePayload')
        for body in ('tempf=68', 'passkey=keyS&tempf=68', 'PASSKEY=keys&tempf=68',
                     'PASSKEY=unknownSecret&tempf=68', 'PASSKEY=keyA&tempf=68'):
            with self.subTest(body=body):
                self.request(self.push, REPORT, 403, body)
        for extra in ('PASSKEY=keyS', 'tempf=77', '%74empf=77', 'broken=%ZZ', 'broken=privatePayload%'):
            with self.subTest(extra=extra):
                self.request(self.push, REPORT, 400, SAMPLE + '&' + extra)
        self.counts(0, 0)
        stats = self.request(self.health, '/metrics', 200).splitlines()
        self.assertIn('hdb_source_errors_total{source="0",reason="auth"} 5', stats)
        self.assertIn('hdb_source_errors_total{source="1",reason="auth"} 1', stats)

        # Isolate single readings for exact counts independent of derived weather indices.
        self.request(self.push, REPORT, 204, 'PASSKEY=keyS&tempf=68')
        self.request(self.push, REPORT.rstrip('/'), 204, 'PASSKEY=keyS&humidity=42')
        self.request(self.push, '/roof', 204, 'PASSKEY=key%41&tempf=68')
        self.request(self.push, '/roof/', 204, 'PASSKEY=keyB&tempf=77')
        self.request(self.push, '/roof', 204, 'PASSKEY=keyB&humidity=44')
        self.request(self.other, REPORT, 204, 'PASSKEY=keyF&tempf=68&humidity=43')
        self.counts(2, 3)

        # SIGTERM should flush even a partially filled 10-second HTTP batch.
        self.app.terminate()
        self.assertEqual(self.app.wait(timeout=5), 0, self.log.read_text())
        console = self.console.read_text()
        self.sanitized(self.log.read_text() + console)
        units = []
        for line in console.splitlines():
            _, name, _, value, unit = line.split()
            units.append((name, Decimal(value), unit))
        self.assertCountEqual(units, [
            ('garden.temp', 20, '°C'), ('garden.humidity', 42, '%'),
        ])
        samples = []
        for line in self.sink.lines:
            name, value, timestamp = line.split()
            self.assertGreater(int(timestamp), 0)
            samples.append((name, Decimal(value)))
        self.assertCountEqual(samples, [
            ('garden_temp', 20), ('humidity', 42), ('field_temp', 20), ('field_humidity', 43),
            ('temp{sensor="east"}', 20),
            ('temp{sensor="west"}', 25), ('humidity{sensor="west"}', 44),
        ])


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Ecowitt.binary)
    Ecowitt.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
