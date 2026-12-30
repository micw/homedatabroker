"""After cargo build: python3 tests/tls.py [--mqtt] (OpenSSL 3; optional Mosquitto tools)."""

import argparse
import os
import re
import signal
import socket
import ssl
import subprocess
import tempfile
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler
from pathlib import Path

HOST = '127.0.0.1'
BINARY = Path('target/debug/homedatabroker').resolve()
DUMMY = """type: dummy
    cron: '* * * * * *'
    metrics: [{id: power}]"""


def run(*args):
    subprocess.run(args, check=True, timeout=5, stdout=subprocess.DEVNULL)


@contextmanager
def running(*args, stdout=None):
    with subprocess.Popen(args, stdout=stdout) as child:
        try:
            yield child
        finally:
            child.terminate()
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
                raise


def certificates():
    for name in ('trusted', 'other'):
        run('openssl', 'req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
            '-nodes', '-days', '1', '-subj', f'/CN={name}', '-addext', 'basicConstraints=critical,CA:TRUE',
            '-addext', 'keyUsage=critical,keyCertSign,cRLSign', '-keyout', name + '.key', '-out', name + '.pem')
    run('openssl', 'req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
        '-CA', 'trusted.pem', '-CAkey', 'trusted.key', '-nodes', '-days', '1', '-subj', '/CN=collector',
        '-addext', 'basicConstraints=CA:FALSE', '-addext', f'subjectAltName=IP:{HOST}',
        '-keyout', 'server.key', '-out', 'server.pem')
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain('server.pem', 'server.key')
    return context


class Collector(BaseHTTPRequestHandler):
    received = False

    def do_POST(self):
        # The dummy leg supplies a complete HTTP pair, the MQTT leg none.
        expected = [] if self.server == 'mqtt' else ['Basic c3VuOnNhbXBsZQ==']
        if self.headers.get_all('Authorization', []) != expected:
            raise AssertionError('unexpected HTTPS authentication')
        size = int(self.headers['Content-Length'])
        if self.path != '/import' or not 0 < size <= 1024:
            raise AssertionError('unexpected request')
        value = rb'427' if self.server == 'mqtt' else rb'[0-9.eE+-]+'
        if not re.fullmatch(rb'power ' + value + rb' [0-9]{10}\n', self.rfile.read(size)):
            raise AssertionError('unexpected metric line')
        self.send_response(204)
        self.end_headers()
        self.received = True


def check(context, roots, source=DUMMY):
    with socket.create_server((HOST, 0)) as listener:
        listener.settimeout(8)
        credentials = 'username: sun\n    password: sample' if source == DUMMY else ''
        Path('test.yaml').write_text(f"""sources:
  - id: input
    {source}
outputs:
  - id: collector
    type: openmetrics
    {credentials}
    url: https://{HOST}:{listener.getsockname()[1]}/import
    batch: {{maxSamples: 1}}
    metrics: [{{source: input.power}}]
""")
        os.environ['SSL_CERT_FILE'] = str(Path(roots).resolve())
        with running(BINARY, 'run', '--config', 'test.yaml') as child:
            conn, peer = listener.accept()
            with conn:
                conn.settimeout(3)
                try:
                    tls = context.wrap_socket(conn, server_side=True)
                except ssl.SSLError as error:
                    if roots != 'other.pem' or error.reason != 'TLSV1_ALERT_UNKNOWN_CA':
                        raise
                else:
                    with tls:
                        if roots != 'trusted.pem':
                            raise AssertionError('client accepted untrusted server')
                        kind = 'dummy' if source == DUMMY else 'mqtt'
                        if not Collector(tls, peer, kind).received:
                            raise AssertionError('missing HTTPS POST')
            if child.poll() is not None:
                raise AssertionError('broker stopped unexpectedly')


def mqtt(context):
    with socket.create_server((HOST, 0)) as probe:
        port = probe.getsockname()[1]
    run('mosquitto_passwd', '-b', '-c', 'users', 'sensor', 'synthetic')
    Path('mqtt.conf').write_text(f"""listener {port} {HOST}
certfile server.pem
keyfile server.key
allow_anonymous false
password_file users
""")
    with running('mosquitto', '-c', 'mqtt.conf') as server:
        deadline = time.monotonic() + 4
        while True:
            try:
                with socket.create_connection((HOST, port), timeout=1):
                    break
            except ConnectionRefusedError:
                if server.poll() is not None or time.monotonic() >= deadline:
                    raise
                time.sleep(0.05)
        client = ['-h', HOST, '-p', str(port), '--cafile', 'trusted.pem', '-u', 'sensor', '-P', 'synthetic']
        publish = ['mosquitto_pub', *client, '-t', 'test/power', '-r', '-q', '1', '-m']
        connection = f"""type: mqtt
    mqttHost: {HOST}
    mqttPort: {port}
    mqttTls: true
    mqttUsername: sensor
    mqttPassword: synthetic"""
        source = f"""{connection}
    subscribe: [{{topics: [test/power], metric: power, retained: accept}}]"""
        run(*publish, '427')
        check(context, 'trusted.pem', source)

        run(*publish, '4.27050e2')
        Path('test.yaml').write_text(f"""sources:
  - id: input
    {source}
outputs:
  - id: publisher
    {connection}
    metrics: [{{source: input.power, topic: test/result}}]
""")
        # Subscribe to the result first. The retained input proves the observer is ready
        # before starting the broker, even when the result is not retained.
        with running('mosquitto_sub', *client, '-t', 'test/result', '-t', 'test/power',
                     '-v', '-C', '2', '-W', '8', stdout=subprocess.PIPE) as observer:
            if observer.stdout.readline() != b'test/power 4.27050e2\n':
                raise AssertionError('missing retained MQTT input')
            with running(BINARY, 'run', '--config', 'test.yaml'):
                result, _ = observer.communicate(timeout=9)
                if observer.returncode != 0 or result != b'test/result 427.050\n':
                    raise AssertionError('unexpected MQTT decimal publication')


def stop(signum, frame):
    raise SystemExit(128 + signum)


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, stop)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--mqtt', action='store_true')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        os.chdir(directory)
        path = os.environ['PATH']
        os.environ.clear()
        os.environ['PATH'] = path
        os.environ.update(HOME=directory, XDG_CONFIG_HOME=directory, SSL_CERT_DIR=directory + '/empty')
        Path('empty').mkdir()
        context = certificates()
        check(context, 'trusted.pem')
        check(context, 'other.pem')
        print('HTTPS trusted POST and unknown CA rejection passed')
        if args.mqtt:
            mqtt(context)
            print('Authenticated MQTT over TLS to HTTPS and MQTT decimal publishing passed')
