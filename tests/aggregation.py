"""Loopback MQTT → scheduled sums → console: python3 -B tests/aggregation.py [--binary PATH]."""

import argparse
import signal
import unittest
from http.client import HTTPConnection
from itertools import groupby
from pathlib import Path

import solar


def config(port, collector):
    return f"""sources:
  - id: downstream
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - id: strict
        aggregation: sum
        inputMetrics: [upstream.total]
        requireAllInputs: true
        expireInputsAfter: 60s
        unit: W
      - id: lenient
        aggregation: sum
        inputMetrics: [upstream.total]
        unit: W
  - id: upstream
    type: aggregation
    cron: '* * * * * *'
    metrics:
      - id: total
        aggregation: sum
        inputMetrics: [meter.left, meter.right]
        requireAllInputs: true
        expireInputsAfter: 3s
        unit: W
  - id: meter
    type: mqtt
    mqttHost: {solar.HOST}
    mqttPort: {port}
    subscribe:
      - topics: [solar/+]
        extract: RAW
        metric: $(TOPIC:2)
      - topics: [solar/tagged/+]
        extract: RAW
        metric: $(TOPIC:3)
        labels: {{device: other}}
outputs:
  - id: debug
    type: console
    metrics:
      - source: upstream.total
      - source: downstream.strict
      - source: downstream.lenient
  - id: mirror
    type: openmetrics
    url: http://{solar.HOST}:{collector}{solar.MIRROR}
    batch: {{maxSamples: 1}}
    metrics:
      - {{source: downstream.strict, name: total}}
"""


class Aggregation(unittest.TestCase):
    binary = solar.Solar.binary

    def test_expiry_and_recovery(self):
        loop = solar.Solar()
        self.addCleanup(loop.doCleanups)
        loop.setUp()
        loop.yaml.write_text(config(loop.port, loop.server.server_port))
        loop.mosquitto()
        loop.app_log = loop.root / 'app.log'
        loop.app = loop.launch([
            str(Path(self.binary).resolve()), 'run', '--config', loop.yaml,
            '--health-listen', f'{solar.HOST}:{loop.health}',
        ], loop.app_log)
        for topic in ['solar/+', 'solar/tagged/+']:
            loop.until(lambda: f'{topic} (QoS 2)' in loop.log.read_text(), topic)

        def metrics():
            client = HTTPConnection(solar.HOST, loop.health, timeout=2)
            try:
                client.request('GET', '/metrics')
                return client.getresponse().read().decode().splitlines()
            finally:
                client.close()

        def received(count):
            series = f'hdb_source_measurements_total{{source="2"}} {count}'
            loop.until(lambda: series in metrics(), series)

        def wait_for(value, start):
            marker = f' downstream.lenient = {value} W\n'
            loop.until(lambda: marker in loop.app_log.read_text()[start:], marker)
            return loop.app_log.read_text().index(marker, start) + len(marker)

        # No physical observation has a console route. A labeled right must
        # neither complete the pair nor replace an unlabeled observation.
        loop.publish('left', '9007199254740993.10')
        loop.publish('tagged/right', '77')
        received(2)
        cursor = wait_for('0', len(loop.app_log.read_text()))
        loop.publish('left', '9007199254740993.10')
        loop.publish('right', '0.02')
        loop.publish('tagged/right', '88')
        received(5)
        cursor = wait_for('9007199254740993.12', cursor)
        cursor = wait_for('0', cursor)
        loop.publish('right', '0.03')
        loop.publish('left', '9007199254740993.10')
        received(7)
        wait_for('9007199254740993.13', cursor)
        lines = metrics()
        for source in (0, 1):
            prefix = f'hdb_aggregation_unavailable_total{{source="{source}",reason='
            self.assertIn(prefix + '"overflow"} 0', lines)
            self.assertTrue(any(line.startswith(prefix + '"missing"}') and int(line.split()[1]) >= 2
                                for line in lines))
        loop.app.terminate()
        self.assertEqual(loop.app.wait(timeout=4), 0, loop.app_log.read_text())

        # Compare whole ticks after drain. A publish may race a tick, but a
        # downstream sum must never lag an upstream change, even at expiry.
        ticks = {}
        for line in loop.app_log.read_text().splitlines():
            stamp, _, sample = line.partition(' ')
            if sample.startswith(('upstream.', 'downstream.')):
                ticks.setdefault(stamp, []).append(sample)
        states = []
        for stamp, samples in ticks.items():
            total = next((s.split()[2] for s in samples if s.startswith('upstream.total ')), None)
            states.append(total)
            expected = [f'downstream.lenient = {total or "0"} W']
            if total is not None:
                expected += [f'upstream.total = {total} W', f'downstream.strict = {total} W']
            self.assertCountEqual(samples, expected, stamp)
        posted = [body.decode().split()[:2] for _, _, body in loop.server.posts[solar.MIRROR]]
        self.assertEqual(posted, [['total', value] for value in states if value is not None])
        self.assertEqual([value for value, _ in groupby(states)], [
            None, '9007199254740993.12', None, '9007199254740993.13',
        ])


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, solar.cancel)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', default=Aggregation.binary)
    Aggregation.binary = parser.parse_args().binary
    unittest.main(argv=[__file__])
