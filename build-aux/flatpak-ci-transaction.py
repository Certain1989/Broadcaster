# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Restricted host-only libflatpak transaction, without the CLI auth installer."""
import configparser
import hashlib
import os
import platform
import re
import sys
from pathlib import Path


class PolicyError(RuntimeError):
    pass


def require(condition, reason):
    if not condition:
        raise PolicyError(reason)


def valid_ref(ref, arch):
    return re.fullmatch(rf'runtime/[A-Za-z0-9._-]+/{re.escape(arch)}/[A-Za-z0-9._-]+', ref) is not None


def check_remote(root, remote, url, keyhash):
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
    keyring = root / 'repo' / f'{remote}.trustedkeys.gpg'
    require(keyring.is_file() and not keyring.is_symlink(), 'missing remote keyring')
    require(hashlib.sha256(keyring.read_bytes()).hexdigest() == keyhash, 'remote signing key changed')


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
    check_remote(root, remote, url, keyhash)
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
            check_remote(root, remote, url, keyhash)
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
    check_remote(root, remote, url, keyhash)
    installed = {ref.format_ref(): ref.get_origin() for ref in installation.list_installed_refs(None)}
    require(all(valid_ref(ref, arch) and origin == remote for ref, origin in installed.items()), 'unexpected installed ref or origin')
    require(all(ref in installed for ref in refs), 'requested runtime missing')


if __name__ == '__main__':
    try:
        run(sys.argv[1], sys.argv[2], sys.argv[3:])
    except Exception as exc:
        print(f'REMOTE_POLICY_REJECTED: {exc}', file=sys.stderr)
        sys.exit(78)
