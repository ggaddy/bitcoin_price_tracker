#!/usr/bin/env python3
"""Verify the static FROM scratch image and hermetic rqlite persistence without external network."""
import argparse
import json
from pathlib import Path
import subprocess
import tarfile
import tempfile
import time
import uuid

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--engine', default='docker')
parser.add_argument('--image', required=True)
args = parser.parse_args()

volume = 'btc-rqlite-test-' + uuid.uuid4().hex
inspect_container = None
netbox = None
rqlite_container = None
container = None
volume_created = False

helper = 'docker.io/library/python:3.15.3-slim-bookworm@sha256:703fe652e2a2e47adbeaad9e7513221004a80f013c7c2e01a5ddccf2854c43cc'
rqlite_image = 'docker.io/rqlite/rqlite:10.10.2@sha256:27347e3fa5f185cba21ba407d4cb5a56d66fe3952d05937ae8e570788bd73086'


def command(*parts, check=True):
    return subprocess.run([args.engine, *parts], check=check, capture_output=True, text=True)


def ensure_image(image_ref):
    if command('image', 'inspect', image_ref, check=False).returncode != 0:
        command('pull', image_ref)


def probe(code):
    result = command('run', '--rm', '--network', 'container:' + netbox, '--user', '10001:10001',
                     helper, 'python3', '-c', code)
    if result.stdout:
        print(result.stdout.strip())
    return result.stdout


def wait_rqlite_ready():
    deadline = time.monotonic() + 25
    check_code = (
        "import urllib.request; "
        "r = urllib.request.urlopen('http://127.0.0.1:4001/readyz', timeout=2); "
        "assert r.status == 200"
    )
    while time.monotonic() < deadline:
        res = command('run', '--rm', '--network', 'container:' + netbox, '--user', '10001:10001',
                      helper, 'python3', '-c', check_code, check=False)
        if res.returncode == 0:
            return
        time.sleep(0.25)
    raise RuntimeError('rqlite did not become ready: ' + command('logs', rqlite_container, check=False).stderr)


def wait_healthy(target):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        live = command('exec', target, '/usr/local/bin/bitcoin_price_tracker', '--healthcheck', check=False).returncode == 0
        ready = command('exec', target, '/usr/local/bin/bitcoin_price_tracker', '--readycheck', check=False).returncode == 0
        if live and ready:
            return
        time.sleep(0.25)
    logs = command('logs', target, check=False)
    raise RuntimeError('Image did not become healthy/ready: ' + (logs.stdout + logs.stderr))


http = '''
import json, urllib.request, urllib.error
base = 'http://127.0.0.1:3100'
rqlite_base = 'http://127.0.0.1:4001'
def request(path, data=None):
    req = urllib.request.Request(base+path, data=None if data is None else json.dumps(data).encode(), headers={'Content-Type':'application/json'})
    try: response = urllib.request.urlopen(req, timeout=5)
    except urllib.error.HTTPError as error: response = error
    with response:
        return response.status, json.load(response)

def rqlite_request(query_params, statements):
    req = urllib.request.Request(
        f'{rqlite_base}/db/request?{query_params}',
        data=json.dumps(statements).encode(),
        headers={'Content-Type': 'application/json'},
    )
    with urllib.request.urlopen(req, timeout=5) as response:
        payload = json.load(response)
        for item in payload.get('results', []):
            assert 'error' not in item, payload
        return payload['results']
'''

try:
    ensure_image(helper)
    ensure_image(rqlite_image)

    # 1. Static FROM scratch filesystem & ELF audit on the exact candidate image.
    inspect_container = command('create', '--network', 'none', '--read-only', args.image).stdout.strip()
    with tempfile.TemporaryDirectory(prefix='btc-scratch-audit-') as directory:
        rootfs = str(Path(directory) / 'rootfs.tar')
        command('export', '--output', rootfs, inspect_container)
        elf_files = {}
        with tarfile.open(rootfs) as filesystem:
            names = [entry.name.lstrip('./') for entry in filesystem.getmembers() if entry.name.lstrip('./')]
            setuid_files = [entry.name for entry in filesystem if entry.mode & 0o6000]
            dpkg_files = [name for name in names if name.startswith(('var/lib/dpkg', 'var/lib/apt'))]
            so_files = [name for name in names if Path(name).name.endswith('.so') or '.so.' in Path(name).name]
            for entry in filesystem.getmembers():
                if entry.isfile():
                    with filesystem.extractfile(entry) as file:
                        magic = file.read(4)
                        if magic == b'\x7fELF':
                            rel = entry.name.lstrip('./')
                            assert rel not in elf_files, f'Duplicate runtime ELF: {rel}'
                            target = Path(directory) / Path(rel).name
                            target.write_bytes(magic + file.read())
                            elf_files[rel] = target
            ca_bundle = filesystem.extractfile('etc/ssl/certs/ca-certificates.crt').read()
            passwd = filesystem.extractfile('etc/passwd').read().decode()
            group = filesystem.extractfile('etc/group').read().decode()
        assert not setuid_files, f'Runtime must omit setuid/setgid entries: {sorted(setuid_files)}'
        assert not dpkg_files, f'Static scratch image must contain zero Debian package metadata: {sorted(dpkg_files)}'
        assert not so_files, f'Static scratch image must contain zero dynamic .so libraries: {sorted(so_files)}'
        assert set(elf_files) == {'usr/local/bin/bitcoin_price_tracker'}, f'Unexpected ELFs in scratch image: {sorted(elf_files)}'
        assert b'BEGIN CERTIFICATE' in ca_bundle, 'CA bundle missing from scratch image'
        assert '10001:10001' in passwd and ':10001:' in group, (passwd, group)

        binary = str(elf_files['usr/local/bin/bitcoin_price_tracker'])
        program_headers = subprocess.run(['readelf', '--program-headers', '--wide', binary],
                                         check=True, capture_output=True, text=True).stdout
        dynamic = subprocess.run(['readelf', '--dynamic', '--wide', binary],
                                 check=True, capture_output=True, text=True).stdout
        assert 'INTERP' not in program_headers, f'Static binary must not request an ELF interpreter:\n{program_headers}'
        assert '(NEEDED)' not in dynamic, f'Static binary must link zero shared libraries:\n{dynamic}'
        print('Exact FROM scratch image contains only the static musl executable, CA roots, and nonroot passwd/group (0 .deb, 0 .so).')

    # 2. Hermetic air-gapped (--network none) rqlite + tracker runtime checks.
    command('volume', 'create', volume)
    volume_created = True
    command('run', '--rm', '--network', 'none', '--user', '0:0', '-v', volume + ':/rqlite/file',
            helper, 'chown', '-R', '1000:1000', '/rqlite/file')
    netbox = command('run', '-d', '--network', 'none', helper, 'python3', '-c', 'import time; time.sleep(3600)').stdout.strip()
    rqlite_container = command(
        'run', '-d', '--network', 'container:' + netbox,
        '--user', '1000:1000', '--read-only', '--cap-drop=ALL',
        '--security-opt=no-new-privileges', '-v', volume + ':/rqlite/file',
        '--entrypoint', 'rqlited', rqlite_image,
        '-node-id', 'node-1', '-http-addr', '127.0.0.1:4001',
        '-raft-addr', '127.0.0.1:4002', '-fk', '/rqlite/file/data'
    ).stdout.strip()
    wait_rqlite_ready()

    container = command(
        'create', '--network', 'container:' + netbox, '--read-only', '--cap-drop=ALL',
        '--security-opt=no-new-privileges',
        '-e', 'BIND_ADDRESS=0.0.0.0:3100',
        '-e', 'RQLITE_URL=http://127.0.0.1:4001',
        '-e', 'SHUTDOWN_SECONDS=5',
        '-e', 'BACKGROUND_REFRESH=false',
        args.image
    ).stdout.strip()
    command('start', container)
    wait_healthy(container)

    config = json.loads(command('inspect', container).stdout)[0]['Config']
    image_environment = dict(entry.split('=', 1) for entry in config.get('Env', []) if '=' in entry)
    assert image_environment.get('LANG') == 'C', 'Image must use LANG=C'
    assert image_environment.get('LC_ALL') == 'C', 'Image must use LC_ALL=C'
    assert config.get('Healthcheck', {}).get('Test'), 'Image lacks HEALTHCHECK metadata; use podman build --format docker'
    user = command('inspect', '--format', '{{.Config.User}}', container).stdout.strip()
    assert user == '10001:10001', user
    assert command('exec', container, '/bin/sh', '-c', 'true', check=False).returncode != 0, 'Runtime unexpectedly includes a shell'

    probe(http + '''
assert request('/health') == (200, {'status': 'ok'})
assert request('/ready') == (200, {'status': 'ok'})
status, data = request('/api/price')
assert status == 503 and data['status'] == 'UNAVAILABLE'
assert data['active_viewers'] == 0
print('Non-root startup, configured bind address, empty health/ready and price responses passed.')
''')
    command('stop', '--time', '10', container)
    assert command('inspect', '--format', '{{.State.ExitCode}}', container).stdout.strip() == '0'
    assert 'HTTP shutdown completed' in command('logs', container).stdout

    # Seed rqlite while the tracker container is stopped so startup warms StoredPriceState from Raft.
    probe(http + '''
import time
now = int(time.time())
statements = [
    ["INSERT OR REPLACE INTO snapshot_meta (singleton_id, fetched_at_unix, warnings_json, refreshed_source) VALUES (1, ?, '[]', 'all')", now],
]
for index, (name, kind) in enumerate([('CoinGecko', 'aggregate'), ('Coinbase', 'spot'), ('Kraken', 'last_trade'), ('Gemini', 'bid')]):
    statements.append(["INSERT OR REPLACE INTO source_quotes (source, price_usd, last_success_at_unix, quote_kind) VALUES (?, ?, ?, ?)", name, 100000 + index * 100, now, kind])
    statements.append(["UPDATE provider_health SET attempt_outcome='success', attempted_at_unix=?, error_category=NULL, error_message=NULL, http_status=NULL WHERE source=?", now, name])
rqlite_request('transaction', statements)
''')

    command('start', container)
    wait_healthy(container)
    probe(http + '''
status, data = request('/api/price')
assert status == 200 and data['status'] == 'LIVE' and data['active_viewers'] == 0
for active in [True, False, True, False]:
    assert request('/api/presence', {'session_id':'runtime-test', 'active':active})[0] == 200
    status, data = request('/api/price')
    assert status == 200 and data['active_viewers'] == int(active)
    assert data['average_price'] == 100150 and not data['refresh_succeeded']
    assert all(health['last_attempt']['outcome'] == 'success' for health in data['provider_health'])
status, startup = request('/api/presence', {'session_id':'runtime-startup', 'active':True, 'include_price':True})
assert status == 200 and startup['active_viewers'] == 1
assert startup['price']['status'] == 'LIVE' and startup['price']['average_price'] == 100150
assert not startup['price']['refreshing'] and not startup['price']['refresh_succeeded']
assert request('/api/presence', {'session_id':'runtime-startup', 'active':False}) == (200, {'active_viewers':0})
assert request('/health') == (200, {'status':'ok'})
assert request('/ready') == (200, {'status':'ok'})

# Verify GET /api/events SSE stream and RAII viewer presence drop on disconnect.
sse = urllib.request.urlopen(base + '/api/events', timeout=5)
assert sse.status == 200 and sse.headers.get('Content-Type', '').startswith('text/event-stream')
lines = [sse.readline().decode() for _ in range(5)]
joined = ''.join(lines)
assert 'event: price' in joined and '100150' in joined, joined
assert 'event: news' in joined, joined
assert request('/api/price')[1]['active_viewers'] == 1
sse.close()
for _ in range(40):
    if request('/api/price')[1]['active_viewers'] == 0:
        break
    import time as _t; _t.sleep(0.05)
assert request('/api/price')[1]['active_viewers'] == 0
print('Seeded rqlite quote serving, SSE /api/events RAII presence, cached startup registration and pause/resume passed without upstream calls.')
''')

    command('stop', '--time', '10', container)
    assert command('inspect', '--format', '{{.State.ExitCode}}', container).stdout.strip() == '0'
    assert 'HTTP shutdown completed' in command('logs', container).stdout
    command('start', container)
    wait_healthy(container)
    probe(http + '''
results = rqlite_request('level=weak&associative', [["SELECT int_value FROM schema_meta WHERE key = 'schema_version'"]])
assert results[0]['rows'][0]['int_value'] == 1, results
status, data = request('/api/price')
assert status == 200 and data['active_viewers'] == 0
assert len(data['sources']) == 4
assert [source['price_usd'] for source in data['sources']] == [100000, 100100, 100200, 100300]
assert all(health['last_attempt']['outcome'] == 'success' for health in data['provider_health'])
print('Graceful shutdown and tracker restart persistence against rqlite passed.')
''')

    # Stop rqlite: liveness (/health) and cached /api/price must remain 200 while readiness (/ready) becomes 503.
    command('stop', '--time', '10', rqlite_container)
    probe(http + '''
assert request('/health') == (200, {'status': 'ok'})
assert request('/ready') == (503, {'status': 'unavailable'})
status, cached = request('/api/price')
assert status == 200 and cached['average_price'] == 100150
print('rqlite outage liveness/readiness separation and cached quote continuity passed.')
''')
    command('exec', container, '/usr/local/bin/bitcoin_price_tracker', '--healthcheck')
    assert command('exec', container, '/usr/local/bin/bitcoin_price_tracker', '--readycheck', check=False).returncode != 0

    command('start', rqlite_container)
    wait_rqlite_ready()
    command('exec', container, '/usr/local/bin/bitcoin_price_tracker', '--readycheck')

    invalid_bind = command('run', '--rm', '--network', 'none', '-e', 'BIND_ADDRESS=invalid', args.image, check=False)
    assert invalid_bind.returncode != 0 and 'BIND_ADDRESS' in invalid_bind.stdout + invalid_bind.stderr
    invalid_rqlite = command('run', '--rm', '--network', 'none', '-e', 'RQLITE_URL=ftp://invalid', args.image, check=False)
    assert invalid_rqlite.returncode != 0 and 'RQLITE_URL' in invalid_rqlite.stdout + invalid_rqlite.stderr
    print('rqlite probe recovery and fail-fast configuration checks passed.')

except subprocess.CalledProcessError as error:
    raise RuntimeError(error.stderr or error.stdout) from error
finally:
    for target in (inspect_container, container, rqlite_container, netbox):
        if target:
            command('rm', '-f', target, check=False)
    if volume_created:
        command('volume', 'rm', volume, check=False)
