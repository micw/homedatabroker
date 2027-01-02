"""Loopback Mosquitto → HDB → WSS: python3 -B tests/forward_tls.py [--binary PATH].

Requires OpenSSL 3, mosquitto and mosquitto_pub. No live broker or user credentials.
"""

import argparse
import base64
import hashlib
import io
import json
import os
import re
import select
import signal
import socket
import ssl
import subprocess
import tempfile
from contextlib import contextmanager
from datetime import datetime
from http.client import parse_headers
from pathlib import Path
from time import monotonic, sleep, time

import tls

# RFC 8032 §7.1, TEST 1, with its private key in expanded MeshCore format.
PUBLIC = 'D75A980182B10AB7D54BFED3C964073A0EE172F3DAA62325AF021A68F707511A'
EXPANDED = ('307C83864F2833CB427A2EF1C00A013CFDFF2768D980C0A3A520F006904DE94F'
            '9B4F0AFE280B746A778684E75442502057B7473A03F08F96F5A38E9287E01F8F')
OTHER = '3D4017C3E843895A92B70AA74D1B7EBC9C982CCF2EC4968CC0CD55F12AF4660C'
KEY = Path('synthetic-identity.key')
PUBLIC_FILE = Path('synthetic-identity.pub')
CONFIG = Path('test.yaml')
SOURCE = f'meshcore/{PUBLIC}'
TARGET = f'meshcore/LEJ/{PUBLIC}'
MALFORMED = 'invalid-synthetic-private-key'


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def config(source, sink):
    return f"""sources:
  - id: radio
    type: mqtt
    mqttHost: {tls.HOST}
    mqttPort: {source}
    subscribe:
      - topics: [{SOURCE}/packets]
        extract: MESSAGE
        message: packets
        qos: 0
        retained: ignore
        validate: {{type: meshcorePacket, originId: {PUBLIC}}}
      - topics: [{SOURCE}/status]
        extract: MESSAGE
        message: status
        qos: 0
        retained: ignore
        validate: {{type: meshcoreStatus, originId: {PUBLIC}}}
outputs:
  - id: observer
    type: mqtt
    mqttHost: localhost
    mqttPort: {sink}
    mqttTls: true
    mqttTransport: websocket
    mqttPath: /mqtt
    mqttClientId: synthetic-id
    authentication:
      type: meshcore
      publicKey: {PUBLIC}
      privateKeyFile: {json.dumps(str(KEY.resolve()))}
    lastWill:
      topic: {TARGET}/status
      qos: 1
      retain: true
      payload: {{origin_id: {PUBLIC}, origin: dach1, status: offline, timestamp: '$(NOW)'}}
    forward:
      - {{source: radio.packets, topic: {TARGET}/packets, qos: 1, retain: false, delivery: event}}
      - source: radio.status
        topic: {TARGET}/status
        qos: 1
        retain: true
        delivery: state
        expireAfter: 150s
        onExpire: lastWill
"""


def redacted(log):
    for value in (EXPANDED[:32], EXPANDED[-32:], MALFORMED, 'eyJhbGci', 'v1_' + PUBLIC, 'synthetic-observation'):
        require(value.lower().encode() not in log.lower(), 'credential or payload in diagnostics')


def preflight(binary, listener):
    with socket.create_server((tls.HOST, 0)) as source:
        text = config(source.getsockname()[1], listener.getsockname()[1])
        for case, key in [('missing', None), ('malformed', MALFORMED), ('mismatch', EXPANDED),
                          ('missing public', EXPANDED), ('wrong public', EXPANDED)]:
            candidate = text.replace(PUBLIC, OTHER) if case == 'mismatch' else text
            if case.endswith('public'):
                candidate = candidate.replace('      privateKeyFile:',
                    f'      publicKeyFile: {json.dumps(str(PUBLIC_FILE.resolve()))}\n      privateKeyFile:')
            if case == 'wrong public':
                PUBLIC_FILE.write_text(OTHER + '\n')
            CONFIG.write_text(candidate)
            if key:
                KEY.write_text(key + '\n')
            for command, expected in [('validate', 0), ('run', 1)]:
                result = subprocess.run([binary, command, '--config', CONFIG], capture_output=True, timeout=5)
                redacted(result.stdout + result.stderr)
                require(result.returncode == expected, f'{command}: unexpected result for {case} key')
                require(not select.select([source, listener], [], [], 0)[0], 'network access before key check')


def certificates():
    context = tls.certificates()
    # The existing TLS fixture has an IP SAN; WSS also tests a DNS audience.
    tls.run('openssl', 'req', '-new', '-x509', '-newkey', 'ec', '-pkeyopt', 'ec_paramgen_curve:P-256',
            '-CA', 'trusted.pem', '-CAkey', 'trusted.key', '-nodes', '-days', '1', '-subj', '/CN=localhost',
            '-addext', 'basicConstraints=CA:FALSE', '-addext', 'subjectAltName=DNS:localhost',
            '-keyout', 'localhost.key', '-out', 'localhost.pem')
    context.load_cert_chain('localhost.pem', 'localhost.key')
    return context


def upgrade(peer, stream):
    require(stream.readline(1024) == b'GET /mqtt HTTP/1.1\r\n', 'unexpected WebSocket path')
    headers = parse_headers(stream)
    require(headers['Sec-WebSocket-Protocol'] == 'mqtt', 'missing MQTT subprotocol')
    require(headers.get('Upgrade', '').lower() == 'websocket', 'missing WebSocket upgrade')
    require('Authorization' not in headers, 'MQTT credentials must not use HTTP')
    challenge = headers['Sec-WebSocket-Key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
    accept = base64.b64encode(hashlib.sha1(challenge.encode()).digest())
    peer.sendall(b'HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n'
                 b'Sec-WebSocket-Protocol: mqtt\r\nSec-WebSocket-Accept: ' + accept + b'\r\n\r\n')


def read(stream, size):
    data = stream.read(size)
    require(len(data) == size, 'truncated packet')
    return data


def number(stream):
    return int.from_bytes(read(stream, 2), 'big')


def field(stream):
    return read(stream, number(stream))


def packets(stream):
    # Client frames are masked binary data. MQTT packets need not align with frames.
    def frames():
        while True:
            opcode, size = read(stream, 2)
            require(opcode == 0x82 and 128 <= size < 255, 'expected small masked binary frame')
            length = number(stream) if size == 254 else size - 128
            mask = read(stream, 4)
            for i, byte in enumerate(read(stream, length)):
                yield byte ^ mask[i % 4]

    wire = frames()
    while True:
        header, length = next(wire), next(wire)
        if length >= 128:
            high = next(wire)
            require(high < 128, 'oversized MQTT packet')
            length = length - 128 + high * 128
        yield header, io.BytesIO(bytes(next(wire) for _ in range(length)))


def verify_token(token, started):
    require(re.fullmatch(rb'[\w-]+\.[\w-]+\.[0-9A-F]{128}', token), 'unexpected MeshCore JWT format')
    header, claims, signature = token.split(b'.')
    require(json.loads(base64.urlsafe_b64decode(header + b'==')) == {'alg': 'Ed25519', 'typ': 'JWT'},
            'unexpected JWT header')
    body = json.loads(base64.urlsafe_b64decode(claims + b'=='))
    issued = body['iat']
    require(type(issued) is int and int(started) <= issued <= int(time()), 'stale JWT')
    require(body == dict(publicKey=PUBLIC, aud='localhost', iat=issued, exp=issued + 86400), 'unexpected claims')
    # RFC 8410 SubjectPublicKeyInfo prefix for a raw Ed25519 public key.
    Path('public.der').write_bytes(bytes.fromhex('302a300506032b6570032100' + PUBLIC))
    Path('signed').write_bytes(header + b'.' + claims)
    Path('signature').write_bytes(bytes.fromhex(signature.decode()))
    tls.run('openssl', 'pkeyutl', '-verify', '-pubin', '-keyform', 'DER', '-inkey', 'public.der',
            '-rawin', '-in', 'signed', '-sigfile', 'signature')


def will(payload, started):
    body = json.loads(payload)
    stamp = body.pop('timestamp')
    require(body == dict(origin_id=PUBLIC, origin='dach1', status='offline'), 'unexpected last will')
    require(re.fullmatch(r'\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z', stamp), 'invalid will timestamp')
    require(started - 0.001 <= datetime.fromisoformat(stamp[:-1] + '+00:00').timestamp() <= time(), 'stale will')


def connect(packet, started):
    header, body = packet
    # MQTT 3.1.1: username, password, retained QoS 1 will and clean session.
    require(header == 0x10 and read(body, 8) == b'\x00\x04MQTT\x04\xee', 'unexpected CONNECT flags')
    read(body, 2)  # keepalive
    require(field(body) == b'synthetic-id', 'wrong client ID')
    require(field(body) == f'{TARGET}/status'.encode(), 'wrong will topic')
    will(field(body), started)
    require(field(body) == f'v1_{PUBLIC}'.encode(), 'wrong username')
    verify_token(field(body), started)
    require(not body.read(), 'trailing CONNECT payload')


def publication(peer, packet, name, expected=None):
    header, body = packet
    require(header == (0x33 if name == 'status' else 0x32), 'wrong PUBLISH QoS or retain flag')
    require(field(body) == f'{TARGET}/{name}'.encode(), 'wrong forwarded topic')
    packet_id = read(body, 2)
    require(packet_id != b'\x00\x00', 'missing packet ID')
    payload = body.read()
    if expected is not None:
        require(payload == expected, 'forwarded payload changed')
    peer.sendall(b'\x82\x04\x40\x02' + packet_id)  # binary PUBACK
    return payload


def forward(peer, child, port, started):
    with peer.makefile('rb') as stream:
        upgrade(peer, stream)
        wire = packets(stream)
        connect(next(wire), started)
        peer.sendall(b'\x82\x04\x20\x02\x00\x00')  # binary CONNACK
        # Submit state first: if CONNACK is still being processed it will be
        # sent on admission. Its receipt proves event admission is open.
        for name, fields in [('status', dict(status='online')),
                             ('packets', dict(type='PACKET', direction='rx', raw='1234'))]:
            payload = json.dumps(dict(origin_id=PUBLIC, origin='synthetic-observation', **fields))
            tls.run('mosquitto_pub', '-h', tls.HOST, '-p', str(port), '-t', f'{SOURCE}/{name}', '-m', payload)
            publication(peer, next(wire), name, payload.encode())
        shutdown = time()
        child.terminate()
        will(publication(peer, next(wire), 'status'), shutdown)
        require(child.wait(timeout=5) == 0, 'graceful shutdown failed')


@contextmanager
def application(binary, roots):
    os.environ['SSL_CERT_FILE'] = str(Path(roots).resolve())
    with tempfile.TemporaryFile() as log:
        with subprocess.Popen([binary, 'run', '--config', CONFIG], stdout=log, stderr=log) as child:
            try:
                yield child
            finally:
                if child.poll() is None:
                    child.kill()
                    child.wait()
                log.seek(0)
                redacted(log.read())


def logged(text):
    deadline = monotonic() + 5
    while text not in Path('mqtt.log').read_text():
        require(monotonic() < deadline, 'missing Mosquitto startup or subscription')
        sleep(0.02)


def check(binary, context, listener, port, trusted):
    started = time()
    with application(binary, 'trusted.pem' if trusted else 'other.pem') as child:
        if trusted:
            # Lose a session after CONNECT. Require a newly issued credential
            # and fresh Will on the next handshake, not a cached signed token.
            conn, _ = listener.accept()
            with conn, context.wrap_socket(conn, server_side=True) as peer:
                peer.settimeout(5)
                with peer.makefile('rb') as stream:
                    upgrade(peer, stream)
                    connect(next(packets(stream)), started)
                    after = int(time()) + 1
                    while time() < after:
                        sleep(0.02)
                    started = time()
        conn, _ = listener.accept()
        with conn:
            conn.settimeout(5)
            try:
                peer = context.wrap_socket(conn, server_side=True)
            except ssl.SSLError as error:
                if trusted or error.reason != 'TLSV1_ALERT_UNKNOWN_CA':
                    raise
                require(child.poll() is None, 'untrusted server stopped application')
                return
            with peer:
                require(trusted, 'client accepted an untrusted CA')
                logged(f'{SOURCE}/packets (QoS 0)')
                logged(f'{SOURCE}/status (QoS 0)')
                forward(peer, child, port, started)


def forwarding(binary, context, listener):
    with socket.create_server((tls.HOST, 0)) as probe:
        port = probe.getsockname()[1]
    KEY.write_text(EXPANDED + '\n')
    PUBLIC_FILE.write_text(PUBLIC.lower() + '\n')
    CONFIG.write_text(config(port, listener.getsockname()[1]).replace('      privateKeyFile:',
        f'      publicKeyFile: {json.dumps(str(PUBLIC_FILE.resolve()))}\n      privateKeyFile:'))
    Path('mqtt.conf').write_text(f'listener {port} {tls.HOST}\nallow_anonymous true\nlog_dest stdout\n')
    with Path('mqtt.log').open('wb') as log, tls.running('mosquitto', '-c', 'mqtt.conf', '-v', stdout=log):
        logged(' running')
        check(binary, context, listener, port, True)
        check(binary, context, listener, port, False)


if __name__ == '__main__':
    signal.signal(signal.SIGTERM, tls.stop)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, default=tls.BINARY)
    binary = parser.parse_args().binary.resolve()
    with tempfile.TemporaryDirectory() as root, socket.create_server((tls.HOST, 0)) as listener:
        listener.settimeout(8)
        os.chdir(root)
        path = os.environ['PATH']
        os.environ.clear()
        os.environ.update(PATH=path, HOME=root, XDG_CONFIG_HOME=root, SSL_CERT_DIR=root + '/empty')
        Path('empty').mkdir()
        context = certificates()
        preflight(binary, listener)
        forwarding(binary, context, listener)
        print('MeshCore key preflight, signed WSS forwarding, retained will and unknown CA rejection passed')
