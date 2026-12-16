# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Validate the official stable descriptor before importing its reviewed key."""
import base64
import configparser
import hashlib
import subprocess
import sys
import tempfile
from pathlib import Path

URL = 'https://dl.flathub.org/repo/'
KEY_SHA256 = '8bdc20abc4e19c0796460beb5bfe0e7aa4138716999e19c6f2dbdd78cc41aeaa'
FINGERPRINTS = {'6E5C05D979C76DAF93C081354184DD4D907A7CAE', '54A6CDDD8919FB204200D8AC562702E9E3ED7EE8'}


def descriptor_key(path, expected_url=URL, expected_digest=KEY_SHA256):
    if path.stat().st_size > 65536:
        raise ValueError('Excessive Flathub descriptor size')
    parser = configparser.ConfigParser(interpolation=None, strict=True)
    with path.open() as stream:
        parser.read_file(stream)
    section = parser['Flatpak Repo']
    if section['Url'] != expected_url:
        raise ValueError('Flathub stable URL changed')
    key = base64.b64decode(section['GPGKey'], validate=True)
    if hashlib.sha256(key).hexdigest() != expected_digest:
        raise ValueError('Flathub public signing key data changed')
    return key


def check_fingerprints(path):
    with tempfile.TemporaryDirectory(prefix='broadcaster-gpg-observation-') as home:
        p = subprocess.run(['gpg', '--no-options', '--batch', '--homedir', home,
                            '--with-colons', '--show-keys', str(path)],
                           check=True, capture_output=True, text=True, timeout=30)
    records = [line.split(':') for line in p.stdout.splitlines()]
    actual = [r[9] for r in records if r[0] == 'fpr']
    if len(actual) != len(FINGERPRINTS) or set(actual) != FINGERPRINTS:
        raise ValueError('Flathub signing key identities changed')
    print('Flathub verified fingerprints: ' + ', '.join(sorted(actual)), file=sys.stderr)


def canonical_public_key(path):
    # Compare imported public material, not the incidental OSTree keyring file
    # serialization. Use a disposable keyring; no default user keyring or fetch.
    with tempfile.TemporaryDirectory(prefix='broadcaster-gpg-comparison-') as home:
        args = ['gpg', '--no-options', '--batch', '--homedir', home]
        subprocess.run(args + ['--import', str(path)], check=True,
                       capture_output=True, timeout=30)
        return subprocess.run(args + ['--export'], check=True, capture_output=True, timeout=30).stdout


if __name__ == '__main__':
    action = sys.argv[1]
    if action == 'descriptor' and len(sys.argv) == 4:
        output = Path(sys.argv[3])
        output.write_bytes(descriptor_key(Path(sys.argv[2])))
        check_fingerprints(output)
        print(URL)
    elif action == 'keyring' and len(sys.argv) == 4:
        path = Path(sys.argv[2])
        if not path.is_file() or path.is_symlink():
            raise ValueError('Missing Flathub signing keyring')
        check_fingerprints(path)
        expected = Path(sys.argv[3])
        if hashlib.sha256(expected.read_bytes()).hexdigest() != KEY_SHA256:
            raise ValueError('Reviewed Flathub key bytes changed')
        if canonical_public_key(path) != canonical_public_key(expected):
            raise ValueError('Imported Flathub signing material changed')
        print(hashlib.sha256(path.read_bytes()).hexdigest())
    else:
        raise SystemExit('Unknown Flathub policy operation')
