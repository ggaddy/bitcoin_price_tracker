#!/usr/bin/env python3
"""Verify the final image using an isolated volume and network, without providers."""
import argparse
import json
import re
import subprocess
import tarfile
import time
import tempfile
from pathlib import Path
import uuid

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--engine', default='docker')
parser.add_argument('--image', required=True)
args = parser.parse_args()
volume = 'btc-runtime-test-' + uuid.uuid4().hex
container = None
volume_created = False
helper = 'docker.io/library/python:3.15.3-slim-bookworm@sha256:703fe652e2a2e47adbeaad9e7513221004a80f013c7c2e01a5ddccf2854c43cc'


def command(*parts, check=True):
    return subprocess.run([args.engine, *parts], check=check, capture_output=True, text=True)


def probe(code, mount=False):
    options = ['run', '--rm', '--network', 'container:' + container, '--user', '10001:10001']
    if mount:
        options += ['-v', volume + ':/app/data']
    result = command(*options, helper, 'python3', '-c', code)
    if result.stdout:
        print(result.stdout.strip())
    return result.stdout


def run_volume_script(code):
    result = command('run', '--rm', '--network', 'none', '--user', '10001:10001',
                     '-v', volume + ':/app/data', helper, 'python3', '-c', code)
    if result.stdout:
        print(result.stdout.strip())
    return result.stdout


def wait_healthy(target):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        live = command('exec', target, 'bitcoin_price_tracker', '--healthcheck', check=False).returncode == 0
        ready = command('exec', target, 'bitcoin_price_tracker', '--readycheck', check=False).returncode == 0
        if live and ready:
            return
        time.sleep(.25)
    raise RuntimeError('Image did not become healthy/ready: ' + command('logs', target).stdout)


http = '''
import json, urllib.request, urllib.error
base = 'http://127.0.0.1:3100'
def request(path, data=None):
    req = urllib.request.Request(base+path, data=None if data is None else json.dumps(data).encode(), headers={'Content-Type':'application/json'})
    try: response = urllib.request.urlopen(req, timeout=5)
    except urllib.error.HTTPError as error: response = error
    with response:
        return response.status, json.load(response)
'''

try:
    # Pull before creating resources so image downloads do not consume readiness time.
    command('pull', helper)
    command('volume', 'create', volume)
    volume_created = True
    container = command('create', '--network', 'none', '--read-only', '--cap-drop=ALL',
                        '--security-opt=no-new-privileges', '-v', volume + ':/app/data',
                        '-e', 'BIND_ADDRESS=0.0.0.0:3100', '-e', 'SHUTDOWN_SECONDS=5',
                        '-e', 'BACKGROUND_REFRESH=false', args.image).stdout.strip()
    # AUD-07 exceptions depend on these interfaces remaining unused. Inspect the
    # exact image binary, not a separately built host executable.
    with tempfile.TemporaryDirectory(prefix='btc-symbol-review-') as directory:
        reviewed = {'libc.so.6', 'libm.so.6', 'libgcc_s.so.1', 'ld-linux-x86-64.so.2'}
        retired = {'zlib1g', 'libssl3t64', 'libstdc++6', 'libgomp1', 'libzstd1'}
        elf_files = {}
        rootfs = str(Path(directory) / 'rootfs.tar')
        command('export', '--output', rootfs, container)
        with tarfile.open(rootfs) as filesystem:
            setuid_files = [entry.name for entry in filesystem if entry.mode & 0o6000]
            gconv_files = [entry.name for entry in filesystem
                           if 'gconv' in Path(entry.name).parts
                           or Path(entry.name).name.upper().startswith(('CP1255', 'CP1258'))]
            unused_files = [entry.name for entry in filesystem
                            if Path(entry.name).name.startswith(('libz.so', 'libssl.so', 'libcrypto.so',
                                                                *retired))
                            or retired & set(Path(entry.name).parts)]
            for entry in filesystem.getmembers():
                if entry.isfile():
                    with filesystem.extractfile(entry) as file:
                        magic = file.read(4)
                        if magic == b'\x7fELF':
                            name = Path(entry.name).name
                            assert name in reviewed | {'bitcoin_price_tracker'}, f'Unreviewed runtime ELF: {entry.name}'
                            assert name not in elf_files, f'Duplicate runtime ELF: {entry.name}'
                            target = Path(directory) / name
                            target.write_bytes(magic + file.read())
                            elf_files[name] = target
            nsswitch = filesystem.extractfile('etc/nsswitch.conf').read().decode()
        assert not unused_files, f'Runtime must omit retired packages: {sorted(unused_files)}'
        assert not setuid_files, f'Runtime must omit setuid/setgid entries: {sorted(setuid_files)}'
        assert not gconv_files, f'Runtime must omit gconv/CP1255/CP1258 files: {sorted(gconv_files)}'
        assert set(elf_files) == reviewed | {'bitcoin_price_tracker'}, sorted(elf_files)
        for name, path in elf_files.items():
            dynamic = subprocess.run(['readelf', '--dynamic', '--wide', str(path)],
                                     check=True, capture_output=True, text=True).stdout
            dependencies = set(re.findall(r'\(NEEDED\).*?\[(.*?)\]', dynamic))
            assert dependencies <= reviewed, f'Unreviewed dependency of {name}: {sorted(dependencies)}'
        databases = dict(line.split(':', 1) for line in nsswitch.splitlines() if line and not line.startswith('#'))
        assert databases['hosts'].split() == ['files', 'dns'], nsswitch
        assert all(set(backends.split()) <= {'files', 'dns'} for backends in databases.values()), nsswitch
        print('Exact image contains only the release executable and four reviewed native libraries; NSS uses built-in files/dns.')
        binary = str(Path(directory) / 'bitcoin_price_tracker')
        command('cp', container + ':/usr/local/bin/bitcoin_price_tracker', binary)
        symbols = subprocess.run(['readelf', '--dyn-syms', '--wide', binary],
                                 check=True, capture_output=True, text=True).stdout
        imports = {line.split()[7].split('@')[0] for line in symbols.splitlines()
                   if len(line.split()) >= 8 and line.split()[6] == 'UND'}
        blocked = {'strfmon', 'strfmon_l', '__strfmon_l',
                   'ns_printrr', 'ns_printrrf', 'fp_nquery',
                   '__ns_printrr', '__ns_printrrf', '__fp_nquery'}
        # CVE-2026-84243, CVE-2026-146837, and CVE-2026-146838 concern locale/message
        # catalogs (gettext/catopen) and multibyte CP1255 conversion (wcrtomb/wcsrtombs).
        # Applicability reviews require the app to remain free of these imports.
        blocked |= {prefix + function for prefix in ('', '__') for function in
                    ('gettext', 'dgettext', 'dcgettext', 'ngettext', 'dngettext',
                     'dcngettext', 'textdomain', 'bindtextdomain', 'bind_textdomain_codeset')}
        blocked |= {'catopen', '__catopen', 'catgets', 'catclose'}
        blocked |= {'wcrtomb', 'wcsrtombs', 'wcsnrtombs', 'wctomb', 'wcstombs', 'c32rtomb',
                    '__wcrtomb_chk', '__wcsrtombs_chk', '__wcsnrtombs_chk',
                    '__wctomb_chk', '__wcstombs_chk'}
        blocked |= {'iconv', 'iconv_open', 'iconv_close', 'setlocale', 'uselocale'}
        assert not imports & blocked, f'Review AUD-07 exposure: {sorted(imports & blocked)}'
        cpp_imports = {symbol for symbol in imports if symbol.startswith('_Z')}
        assert not cpp_imports, f'Review AUD-07 C++ exposure: {sorted(cpp_imports)}'
        dynamic = subprocess.run(['readelf', '--dynamic', '--wide', binary],
                                 check=True, capture_output=True, text=True).stdout
        needed = set(re.findall(r'\(NEEDED\).*?\[(.*?)\]', dynamic))
        assert needed and needed <= reviewed, f'Review AUD-07 library exposure: {sorted(needed)}'
        print('AUD-07 release imports and linked-library exposure checks passed.')
    command('start', container)
    wait_healthy(container)
    config = json.loads(command('inspect', container).stdout)[0]['Config']
    image_environment = dict(entry.split('=', 1) for entry in config.get('Env', []) if '=' in entry)
    assert image_environment.get('LANG') == 'C', 'Review AUD-07 locale exposure: image must use LANG=C'
    assert image_environment.get('LC_ALL') == 'C', 'Review AUD-07 locale exposure: image must use LC_ALL=C'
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
print('Non-root startup, configured bind address, empty health and price responses passed.')
''')
    command('stop', '--time', '10', container)
    assert command('inspect', '--format', '{{.State.ExitCode}}', container).stdout.strip() == '0'
    assert 'HTTP shutdown completed' in command('logs', container).stdout
    # Seed SQLite while the single-instance container is stopped so startup
    # warms the in-memory StoredPriceState read cache from the seeded rows.
    run_volume_script('''
import os, sqlite3, time
assert os.stat('/app/data/bitcoin_prices.db').st_uid == 10001
conn = sqlite3.connect('/app/data/bitcoin_prices.db')
now = int(time.time())
conn.execute("INSERT INTO price_snapshots(fetched_at_unix, average_price, spread, warnings_json, refreshed_source) VALUES (?, 100150, 300, '[]', 'all')", (now,))
snapshot = conn.execute('SELECT last_insert_rowid()').fetchone()[0]
for index, (name, kind) in enumerate([('CoinGecko', 'aggregate'), ('Coinbase', 'spot'), ('Kraken', 'last_trade'), ('Gemini', 'bid')]):
    conn.execute('INSERT INTO source_prices(snapshot_id, source, price_usd, last_success_at_unix, quote_kind) VALUES (?, ?, ?, ?, ?)', (snapshot, name, 100000 + index * 100, now, kind))
    conn.execute("UPDATE provider_health SET attempt_outcome='success', attempted_at_unix=?, error_category=NULL, error_message=NULL, http_status=NULL WHERE source=?", (now, name))
conn.commit()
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
print('Seeded quote serving, cached startup registration and pause/resume passed without upstream calls.')
''')
    command('stop', '--time', '10', container)
    assert command('inspect', '--format', '{{.State.ExitCode}}', container).stdout.strip() == '0'
    assert 'HTTP shutdown completed' in command('logs', container).stdout
    command('start', container)
    wait_healthy(container)
    probe(http + '''
import sqlite3
conn = sqlite3.connect('/app/data/bitcoin_prices.db')
assert conn.execute('PRAGMA user_version').fetchone()[0] == 1
assert conn.execute('SELECT COUNT(*) FROM price_snapshots').fetchone()[0] == 1
status, data = request('/api/price')
assert status == 200 and data['active_viewers'] == 0
assert len(data['sources']) == 4
assert [source['price_usd'] for source in data['sources']] == [100000, 100100, 100200, 100300]
assert all(health['last_attempt']['outcome'] == 'success' for health in data['provider_health'])
conn.execute('ALTER TABLE provider_health RENAME TO unavailable_health')
conn.commit()
assert request('/health') == (200, {'status':'ok'})
assert request('/ready') == (503, {'status':'unavailable'})
print('Graceful shutdown, restart persistence and liveness/readiness separation passed.')
''', mount=True)
    command('exec', container, 'bitcoin_price_tracker', '--healthcheck')
    assert command('exec', container, 'bitcoin_price_tracker', '--readycheck', check=False).returncode != 0
    probe("import sqlite3; c=sqlite3.connect('/app/data/bitcoin_prices.db'); c.execute('ALTER TABLE unavailable_health RENAME TO provider_health'); c.commit()", mount=True)
    command('exec', container, 'bitcoin_price_tracker', '--readycheck')
    invalid = command('run', '--rm', '--network', 'none', '-e', 'BIND_ADDRESS=invalid', args.image, check=False)
    assert invalid.returncode != 0 and 'BIND_ADDRESS' in invalid.stdout + invalid.stderr
    print('Health probe recovery and configuration failure passed.')
    # Exercise the documented bind-mount preparation as well as volume copy-up.
    with tempfile.TemporaryDirectory(prefix='btc-bind-test-') as directory:
        data_dir = Path(directory) / 'data'
        data_dir.mkdir()
        bind_container = None
        try:
            command('run', '--rm', '--network', 'none', '--user', '0:0', '-v', str(data_dir) + ':/app/data',
                    helper, 'chown', '10001:10001', '/app/data')
            bind_container = command('run', '-d', '--network', 'none', '--read-only', '--cap-drop=ALL',
                                     '--security-opt=no-new-privileges', '-v', str(data_dir) + ':/app/data', args.image).stdout.strip()
            deadline = time.monotonic() + 20
            while time.monotonic() < deadline:
                if command('exec', bind_container, 'bitcoin_price_tracker', '--readycheck', check=False).returncode == 0:
                    break
                time.sleep(.25)
            else:
                raise RuntimeError('Owned bind mount did not become healthy')
            command('stop', '--time', '35', bind_container)
            assert command('inspect', '--format', '{{.State.ExitCode}}', bind_container).stdout.strip() == '0'
            print('Non-root bind-mount ownership and startup passed.')
        finally:
            if bind_container:
                command('rm', '-f', bind_container, check=False)
            # Clear only this temporary test directory from the engine namespace,
            # so rootless UID mappings cannot leave host-inaccessible test files.
            command('run', '--rm', '--network', 'none', '--user', '0:0', '-v', str(data_dir) + ':/mount',
                    helper, 'python3', '-c',
                    "from pathlib import Path; import shutil; [(shutil.rmtree(p) if p.is_dir() else p.unlink()) for p in Path('/mount').iterdir()]")

except subprocess.CalledProcessError as error:
    raise RuntimeError(error.stderr or error.stdout) from error
finally:
    if container:
        command('stop', '--time', '10', container, check=False)
        command('rm', '-f', container, check=False)
    if volume_created:
        command('volume', 'rm', volume, check=False)
