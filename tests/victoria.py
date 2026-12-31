"""Local ADR 0007 smoke: python3 tests/victoria.py /path/to/victoria-metrics-prod [target/debug/homedatabroker]

Linux amd64: extract victoria-metrics-linux-amd64-v1.156.0.tar.gz from
https://github.com/VictoriaMetrics/VictoriaMetrics/releases/tag/v1.156.0
SHA256 54409ea381db0316f0bf6f242c718bc498085eb1eb37520b73526e6d86891601
The optional broker leg needs Mosquitto 2.x and paho-mqtt.
"""

import argparse
import json
import signal
import socket
import subprocess
import time
from contextlib import contextmanager
from http.client import HTTPConnection
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import urlencode

HOST = '127.0.0.1'
IMPORT = '/api/v1/import/prometheus'
NAMES = ['power', 'yieldtotal', 'yieldday', 'frequency', 'temperature']


def port():
    with socket.socket() as sock:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]


@contextmanager
def running(directory, *args, stderr=None):
    process = subprocess.Popen(args, cwd=directory, stderr=stderr)
    try:
        yield process
    finally:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def wait_for(check, *children):
    deadline = time.monotonic() + 10
    while time.monotonic() < deadline:
        for child in children:
            if child.poll() is not None:
                raise RuntimeError(f'{child.args[0]} exited with {child.returncode}')
        try:
            if check():
                return
        except ConnectionRefusedError:
            pass
        time.sleep(0.1)
    raise TimeoutError(f'waiting for {check.__name__}')


def request(vm, path, body=None):
    conn = HTTPConnection(HOST, vm, timeout=3)
    try:
        conn.request('GET' if body is None else 'POST', path, body,
                     {'Content-Type': 'text/plain; charset=utf-8'})
        response = conn.getresponse()
        if not 200 <= response.status < 300:
            raise RuntimeError(f'{path}: HTTP {response.status}')
        return response.read().decode()
    finally:
        conn.close()


def samples(vm, start, end):
    # Raw export, not a resampled PromQL range query. Keep multiplicity.
    request(vm, '/internal/force_flush')
    query = urlencode({'match[]': '{__name__!=""}', 'start': start, 'end': end})
    for line in request(vm, '/api/v1/export?' + query).splitlines():
        row = json.loads(line)
        for ts, value in zip(row['timestamps'], row['values'], strict=True):
            yield row['metric'], ts, value


def fixed_import(vm):
    request(vm, IMPORT, 'repeat 42.5 1700000000\nrepeat 43 1700000000\n'
            'large 9007199254740993 1700000001\n')
    actual = sorted((m['__name__'], t, v) for m, t, v in samples(vm, 1699999999, 1700000002))
    expected = [('large', 1700000001000, 2**53), ('repeat', 1700000000000, 42.5),
                ('repeat', 1700000000000, 43)]
    if actual != expected:
        raise AssertionError(actual)
    print('Raw VM export:', actual)


def bridge(directory, broker, vm):
    from paho.mqtt.publish import multiple
    from sml import frame, readings

    mqtt = port()
    topics = [f'solar/+/{"0" if name in ("frequency", "temperature") else "+"}/{name}'
              for name in NAMES]
    routes = [{'source': 'mqtt.solar.' + name, 'name': name} for name in NAMES]
    for name in ('totalEnergy', 'power', 'voltage'):
        routes.append({'source': 'mqtt.plug.' + name, 'name': name})
    routes.extend({'source': 'mqtt.grid.' + name, 'name': name}
                  for name in ('powerTotal', 'energyImportTotal'))
    config = directory / 'bridge.yaml'
    config.write_text(f'''sources:
  - id: mqtt
    type: mqtt
    mqttHost: {HOST}
    mqttPort: {mqtt}
    subscribe:
      - topics: {json.dumps(topics)}
        metric: solar.$(TOPIC:4)
        labels:
          type: solar
          meter: $(TOPIC:2)
          channel: $(TOPIC:3)
      - topics: [steckdose/+/SENSOR]
        extract: JSON
        time: $(JSON:Time)
        labels: {{type: steckdose, meter: $(TOPIC:2)}}
        metrics:
          - name: plug.power
            value: $(JSON:ENERGY.Power)
          - name: plug.totalEnergy
            value: $(JSON:ENERGY.Total)
          - name: plug.voltage
            value: $(JSON:ENERGY.Voltage)
      - topics: [meter/binary]
        extract: SML
        metric: grid.$(SML:NAME)
        labels: {{transport: '$(TOPIC:2)', unit: '$(UNIT)'}}
      - topics: [meter/hex]
        extract: SML_HEX
        metric: grid.$(SML:NAME)
        labels: {{transport: '$(TOPIC:2)', unit: '$(UNIT)'}}
outputs:
  - id: vm
    type: openmetrics
    url: http://{HOST}:{vm}{IMPORT}
    metrics: {json.dumps(routes)}
''')
    topics.append('steckdose/+/SENSOR')
    messages = [('steckdose/01/SENSOR', json.dumps({
        'Time': '2024-01-01T01:00:00.789+01:00',
        'ENERGY': {'Power': 42, 'Total': 12.5, 'Voltage': 231, 'Other': 7},
    }), 1, False)]
    expected = []
    for meter in ['WR17', 'WR18']:
        for name, channel in zip(NAMES, ['01', '01', '01', '0', '0'], strict=True):
            value = len(messages) + 0.5
            messages.append((f'solar/{meter}/{channel}/{name}', str(value), 1, False))
            expected.append(({'__name__': name, 'meter': meter, 'channel': channel,
                              'type': 'solar'}, value))

    # Keep the HTTP assertion for exact u64 values in sml.py: VM stores floats.
    wire = frame(readings(-125))
    for transport, data in [('binary', wire), ('hex', wire.hex())]:
        topic = 'meter/' + transport
        topics.append(topic)
        messages.append((topic, data, 1, False))
        expected.extend([
            ({'__name__': 'powerTotal', 'transport': transport, 'unit': 'WATT'}, -12.5),
            ({'__name__': 'energyImportTotal', 'transport': transport, 'unit': 'WATT_HOUR'}, 2**53),
        ])

    log = directory / 'mosquitto.log'
    with log.open('w') as stream, running(directory, 'mosquitto', '-p', str(mqtt), '-v',
                                         stderr=stream) as server:
        wait_for(lambda: ' running' in log.read_text(), server)
        with running(directory, broker, 'run', '--config', config) as hdb:
            wait_for(lambda: all(topic in log.read_text() for topic in topics), server, hdb)
            start = int(time.time())
            signal.alarm(10)  # paho.publish.multiple has no timeout argument.
            try:
                multiple(messages, hostname=HOST, port=mqtt)
            finally:
                signal.alarm(0)
            wait_for(lambda: len(list(samples(vm, start, int(time.time()) + 1))) >= len(expected),
                     server, hdb)
        if hdb.returncode:
            raise RuntimeError(f'broker shutdown: {hdb.returncode}')
        end = int(time.time())
        actual = list(samples(vm, start, end + 1))
        for metric, ts, value in actual:
            if ts % 1000 or not start <= ts // 1000 <= end:
                raise AssertionError((metric, ts))
            expected.remove((metric, value))
        if expected:
            raise AssertionError(expected)
        print('Solar and SML samples verified:', len(actual))
        device = list(samples(vm, 1704067199, 1704067201))
        wanted = [({'__name__': name, 'meter': '01', 'type': 'steckdose'}, 1704067200000, value)
                  for name, value in [('power', 42), ('totalEnergy', 12.5), ('voltage', 231)]]
        for sample in device:
            wanted.remove(sample)
        if wanted:
            raise AssertionError(wanted)
        print('Socket samples at device time verified:', len(device))


def weather(directory, broker, vm):
    """Exercise both Ecowitt migration examples with synthetic station reports."""
    import yaml

    fields = dict(tempf=68, tempinf=59, humidity=42, humidityin=50, baromrelin=29.92,
                  baromabsin=30, windspeedmph=10, windgustmph=12, maxdailygust=14,
                  winddir=90, rainratein=1, solarradiation=432, uv=2, wh65batt=0)
    for level, suffix in enumerate(['event', 'hourly', 'daily', 'weekly', 'monthly', 'yearly', 'total'], 1):
        fields[suffix + 'rainin'] = level
    for fixture, stations, count in [('ecowitt', ['station'], 11), ('ecowitt-multi', ['east', 'west'], 20)]:
        spec = yaml.safe_load((Path(__file__).parent / 'fixtures' / (fixture + '.yaml')).read_text())
        push = port()
        spec['sources'][0]['listen'] = f'{HOST}:{push}'
        spec['outputs'][0]['url'] = f'http://{HOST}:{vm}{IMPORT}'
        config = directory / 'weather.yaml'
        config.write_text(yaml.safe_dump(spec))
        start = int(time.time()) - 1
        with running(directory, broker, 'run', '--config', config) as child:
            for i, station in enumerate(stations):
                def send():
                    conn = HTTPConnection(HOST, push, timeout=3)
                    try:
                        body = urlencode(dict(fields, PASSKEY='synthetic-' + station, tempf=68 + i * 9))
                        conn.request('POST', '/data/report/', body,
                                     {'Content-Type': 'application/x-www-form-urlencoded'})
                        response = conn.getresponse()
                        if response.status != 204:
                            raise AssertionError(response.status)
                        return True
                    finally:
                        conn.close()
                wait_for(send, child)
        rows = list(samples(vm, start, int(time.time()) + 1))
        for i, station in enumerate(stations):
            sensor = 'home' if station == 'station' else station
            data = [(m, value) for m, _, value in rows if m.get('sensor') == sensor]
            if len(data) != count or len({tuple(sorted(m.items())) for m, _ in data}) != count:
                raise AssertionError((sensor, data))
            def sample(name, value, **labels):
                return dict(labels, __name__=name, sensor=sensor), value

            expected = [sample('wind_direction', 90)]
            if sensor == 'home':
                expected.extend([
                    # VM v1.156 raw export of the exact 1013.2074811900272 hPa sample.
                    sample('airPressure', 1013.20748119, unit='hPa'),
                    sample('rainrate', 25.4, unit='mm/h'),
                    sample('rain', 25.4, period='event', unit='mm'),
                    sample('rain', 76.2, period='day', unit='mm'),
                    sample('wind_speed', 16.09344, period='instant', unit='km/h'),
                    sample('wind_speed', 19.312128, period='gust', unit='km/h'),
                    sample('wind_speed', 22.530816, period='maxdailygust', unit='km/h'),
                    sample('temperature', 20, type='outside', unit='°C'),
                    sample('temperature', 20, type='feelslike', unit='°C'),
                    sample('humidity', 42, type='outside', unit='%'),
                ])
            else:
                expected.extend([
                    sample('temperature', 15, loc='in'), sample('temperature', 20 + i * 5, loc='out'),
                    sample('air_humidity', 50, loc='in'), sample('air_humidity', 42, loc='out'),
                    sample('air_pressure', 1015.9165921023, loc='in'),
                    sample('wind_speed', 16.09344, time='instant'),
                    sample('wind_speed', 19.312128, time='gust'),
                    sample('wind_speed', 22.530816, time='day'),
                    sample('rain_rate', 25.4, unit='mm/h'), sample('solar_radiation', 432),
                    sample('uv_index', 2), sample('battery_state', 0, loc='out'),
                ])
                for level, period in enumerate(['event', 'hour', 'day', 'week', 'month', 'year', 'total'], 1):
                    expected.append(sample('rain', level * 254 / 10, time=period, unit='mm'))
            if len(expected) != count or any(item not in data for item in expected):
                raise AssertionError([item for item in expected if item not in data])
            print('Ecowitt series verified:', sensor, count)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('victoria', type=Path)
    parser.add_argument('broker', nargs='?', type=Path)
    args = parser.parse_args()
    binary = args.victoria.resolve()
    version = subprocess.check_output([binary, '-version'], text=True, timeout=5).strip()
    if 'tags-v1.156.0-' not in version:
        raise RuntimeError(version)
    print(version)
    vm = port()
    with TemporaryDirectory() as tmp, running(tmp, binary, f'-httpListenAddr={HOST}:{vm}',
            '-storageDataPath=data', '-retentionPeriod=10y', '-memory.allowedBytes=128MiB',
            '-loggerLevel=ERROR') as process:
        wait_for(lambda: request(vm, '/health'), process)
        fixed_import(vm)
        if args.broker:
            bridge(Path(tmp), args.broker.resolve(), vm)
            weather(Path(tmp), args.broker.resolve(), vm)
        counter = 'vm_rows_invalid_total{type="prometheus"} 0'
        if counter not in request(vm, '/metrics').splitlines():
            raise AssertionError(f'expected {counter}')
        print(counter)


if __name__ == '__main__':
    # Unwind process contexts on cancellation or a stalled publisher.
    signal.signal(signal.SIGTERM, signal.default_int_handler)
    signal.signal(signal.SIGALRM, signal.default_int_handler)
    main()
