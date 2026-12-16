# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Restricted host-only libflatpak transaction, without the CLI auth installer."""
import configparser
import hashlib
import os
import platform
import re
import resource
import stat
import subprocess
import sys
from pathlib import Path


class PolicyError(RuntimeError):
    pass


def require(condition, reason):
    if not condition:
        raise PolicyError(reason)


def valid_ref(ref, arch):
    return re.fullmatch(rf'runtime/[A-Za-z0-9._-]+/{re.escape(arch)}/[A-Za-z0-9._-]+', ref) is not None


PRIMARY_URL = 'https://dl.flathub.org/repo/'
FALLBACK_URL = 'https://mirrors.ustc.edu.cn/flathub/'
ADDRESS_LIMIT = 6 * 1024**3
FILE_LIMIT = 2 * 1024**3
CPU_LIMIT = 600


def mirror_list(root, remote, url, fallback):
    if remote == 'flathub':
        require(url == PRIMARY_URL and fallback == FALLBACK_URL, 'unreviewed content transport')
    else:
        require(remote == 'fixture' and re.fullmatch(r'http://127\.0\.0\.1:[0-9]+/primary/', url)
                and fallback == url.replace('/primary/', '/mirror/'), 'unreviewed content transport')
    return root / 'content-mirrors.txt', (url + '\n' + fallback + '\n').encode()


def check_remote(root, remote, url, keyhash, fallback=None):
    config = configparser.ConfigParser(interpolation=None, strict=True)
    with (root / 'repo/config').open() as stream:
        config.read_file(stream)
    group = f'remote "{remote}"'
    require([s for s in config.sections() if s.startswith('remote ')] == [group], 'unexpected remote')
    settings = config[group]
    require(settings.get('url') == url, 'unexpected remote URL')
    require(settings.getboolean('gpg-verify', fallback=False), 'commit signatures not enforced')
    require(settings.getboolean('gpg-verify-summary', fallback=False), 'summary signatures not enforced')
    require(not any(k.startswith('xa.authenticator') for k in settings), 'unexpected authenticator metadata')
    require(settings.get('xa.default-token-type', '0') == '0', 'unexpected authentication token policy')
    require(not settings.getboolean('xa.oci', fallback=False), 'unexpected OCI remote')
    if fallback:
        path, expected = mirror_list(root, remote, url, fallback)
        require(path.is_file() and not path.is_symlink(), 'missing controlled content list')
        info = path.stat()
        require(info.st_uid == os.geteuid() and stat.S_IMODE(info.st_mode) == 0o600,
                'unexpected content list ownership or mode')
        require(info.st_size == len(expected) and path.read_bytes() == expected
                and settings.get('contenturl') == 'mirrorlist=' + path.as_uri(),
                'unexpected content list or URL')
        require(not any(k in settings for k in ('metalink', 'proxy', 'gpgkeypath', 'tls-ca-path',
                                                'tls-client-cert-path', 'tls-client-key-path', 'http-headers')),
                'unexpected transport or signing override')
        require(not settings.getboolean('tls-permissive', fallback=False), 'TLS verification disabled')
        require(config['core'].get('min-free-space-size') == '10GB'
                and 'min-free-space-percent' not in config['core'], 'unexpected disk reserve')
    else:
        require('contenturl' not in settings, 'unexpected alternate content URL')
    keyring = root / 'repo' / f'{remote}.trustedkeys.gpg'
    require(keyring.is_file() and not keyring.is_symlink(), 'missing remote keyring')
    require(hashlib.sha256(keyring.read_bytes()).hexdigest() == keyhash, 'remote signing key changed')


def configure_content(root, remote, url, keyhash, fallback):
    require(root.is_absolute() and root.is_dir() and not root.is_symlink(), 'invalid isolated installation')
    require(remote in ('flathub', 'fixture') and re.fullmatch(r'[0-9a-f]{64}', keyhash), 'invalid remote or keyring hash')
    check_remote(root, remote, url, keyhash)
    path, content = mirror_list(root, remote, url, fallback)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'wb') as stream:
        stream.write(content)
    for key, value in ((f'remote "{remote}".contenturl', 'mirrorlist=' + path.as_uri()),
                       ('core.min-free-space-size', '10GB')):
        subprocess.run(['/usr/bin/ostree', f'--repo={root / "repo"}', 'config', 'set', key, value],
                       check=True, timeout=15)
    (root / 'ci-home').mkdir(mode=0o700)
    check_remote(root, remote, url, keyhash, fallback)


def check_limits():
    fields = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)
    require(all(int(fields[key].strip(), 16) == 0 for key in ('CapEff', 'CapPrm', 'CapBnd', 'CapInh', 'CapAmb')),
            'content process retains capabilities')
    require(fields['NoNewPrivs'].strip() == '1', 'no-new-privileges not enforced')
    for kind, bound in ((resource.RLIMIT_AS, ADDRESS_LIMIT), (resource.RLIMIT_FSIZE, FILE_LIMIT),
                        (resource.RLIMIT_CPU, CPU_LIMIT)):
        require(resource.getrlimit(kind) == (bound, bound), 'unexpected content process resource limit')
    require(not any(key in os.environ for key in ('GH_TOKEN', 'GITHUB_TOKEN', 'ACTIONS_RUNTIME_TOKEN',
                                                  'HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY')),
            'unexpected content process credentials or proxy')
    print('CONTENT_LIMIT_ORACLE: no capabilities, no new privileges, bounded address space/file/CPU', flush=True)


def deny(reason):
    # Python exceptions from GObject callbacks can be logged and swallowed by
    # PyGObject. Terminate this disposable transaction process instead.
    print(f'REMOTE_POLICY_REJECTED: {reason}', file=sys.stderr, flush=True)
    os._exit(78)


def run(action, remote, refs):
    import gi
    gi.require_version('Flatpak', '1.0')
    from gi.repository import Flatpak, Gio

    arch = platform.machine()
    require(os.geteuid() == 0 and arch in ('x86_64', 'aarch64'), 'wrong CI installation scope')
    require(action in ('install', 'update') and re.fullmatch(r'[A-Za-z][A-Za-z0-9_-]*', remote), 'invalid action or remote')
    require(refs and all(valid_ref(ref, arch) for ref in refs), 'explicit native runtime refs required')
    root = Path(os.environ['FLATPAK_SYSTEM_DIR'])
    require(root.is_absolute() and root.is_dir() and not root.is_symlink(), 'invalid isolated installation')
    url = os.environ['FLATPAK_CI_REMOTE_URL']
    keyhash = os.environ['FLATPAK_CI_KEYRING_SHA256']
    require(re.fullmatch(r'[0-9a-f]{64}', keyhash), 'invalid keyring hash')
    fallback = os.environ.get('FLATPAK_CI_CONTENT_FALLBACK')
    if fallback:
        check_limits()
    check_remote(root, remote, url, keyhash, fallback)
    # No user authentication service is needed or permitted. In particular,
    # do not connect to a real session bus or autolaunch one during resolution.
    bus = root / 'forbidden-authenticator-bus'
    require(not bus.exists() and not bus.is_symlink(), 'unexpected session bus')
    os.environ['DBUS_SESSION_BUS_ADDRESS'] = f'unix:path={bus}'
    installation = Flatpak.Installation.new_for_path(Gio.File.new_for_path(str(root)), False, None)
    transaction = Flatpak.Transaction.new_for_installation(installation, None)
    transaction.set_no_interaction(True)
    transaction.set_disable_static_deltas(True)
    transaction.set_default_arch(arch)

    # Base class only: never use the CLI/quiet subclasses' nested installers.
    # The auth signal can be emitted before ready-pre-auth during resolution.
    for signal in ('install-authenticator', 'add-new-remote', 'basic-auth-start', 'webflow-start'):
        transaction.connect(signal, lambda *_args, name=signal: deny(name))

    def ready(tx):
        try:
            check_remote(root, remote, url, keyhash, fallback)
            for op in tx.get_operations():
                require(op.get_remote() == remote and valid_ref(op.get_ref(), arch), 'unreviewed remote operation')
                require(op.get_operation_type() in (Flatpak.TransactionOperationType.INSTALL,
                                                     Flatpak.TransactionOperationType.UPDATE), 'unreviewed operation type')
                require(not op.get_requires_authentication(), 'unexpected authentication request')
            return True
        except Exception as exc:
            deny(str(exc))

    transaction.connect('ready-pre-auth', ready)
    transaction.connect('ready', ready)
    installed = {ref.format_ref(): ref.get_origin() for ref in installation.list_installed_refs(None)}
    require(all(valid_ref(ref, arch) and origin == remote for ref, origin in installed.items()), 'unexpected installed ref or origin')
    for ref in refs:
        if action == 'install' and ref not in installed:
            require(transaction.add_install(remote, ref, None), 'cannot queue install')
        else:
            require(ref in installed, 'requested update is not installed')
            require(transaction.add_update(ref, None, None), 'cannot queue update')
    require(transaction.run(None), 'transaction failed')
    check_remote(root, remote, url, keyhash, fallback)
    installed = {ref.format_ref(): ref.get_origin() for ref in installation.list_installed_refs(None)}
    require(all(valid_ref(ref, arch) and origin == remote for ref, origin in installed.items()), 'unexpected installed ref or origin')
    require(all(ref in installed for ref in refs), 'requested runtime missing')


if __name__ == '__main__':
    try:
        if sys.argv[1] == 'configure-content' and len(sys.argv) == 4:
            require(os.geteuid() == 0, 'wrong CI installation scope')
            configure_content(Path(os.environ['FLATPAK_SYSTEM_DIR']), sys.argv[2],
                              os.environ['FLATPAK_CI_REMOTE_URL'], os.environ['FLATPAK_CI_KEYRING_SHA256'], sys.argv[3])
        else:
            run(sys.argv[1], sys.argv[2], sys.argv[3:])
    except Exception as exc:
        print(f'REMOTE_POLICY_REJECTED: {exc}', file=sys.stderr)
        sys.exit(78)
