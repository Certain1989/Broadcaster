# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0
"""Restricted host-only libflatpak transaction, without the CLI auth installer."""
import configparser
import hashlib
import os
import platform
import re
import resource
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


def validate_content_fallback(remote, url, fallback):
    if remote == 'flathub':
        require(url == PRIMARY_URL and fallback == FALLBACK_URL, 'unreviewed content transport')
    else:
        require(remote == 'fixture' and re.fullmatch(r'http://127\.0\.0\.1:[0-9]+/primary/', url)
                and fallback == url.replace('/primary/', '/mirror/'), 'unreviewed content transport')


def primary_missing_object(message, remote, url, ref):
    # The pinned OSTree/Flatpak English diagnostic must identify precisely an
    # ordinary content object on the primary. No metadata/auth/parse retry.
    return re.fullmatch(
        rf'While pulling {re.escape(ref)} from remote {re.escape(remote)}: '
        rf'While fetching {re.escape(url)}objects/[0-9a-f]{{2}}/[0-9a-f]{{62}}\.filez: '
        r'Server returned HTTP 404', message) is not None


def check_remote(root, remote, url, keyhash, fallback=None, alternate=False):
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
        validate_content_fallback(remote, url, fallback)
        require(settings.get('contenturl') == (fallback if alternate else None), 'unexpected content URL')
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
    validate_content_fallback(remote, url, fallback)
    set_config(root, 'core.min-free-space-size', '10GB')
    (root / 'ci-home').mkdir(mode=0o700)
    check_remote(root, remote, url, keyhash, fallback)


def set_config(root, key, value=None):
    args = ['/usr/bin/ostree', f'--repo={root / "repo"}', 'config']
    args += ['unset', key] if value is None else ['set', key, value]
    subprocess.run(args, check=True, timeout=15)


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
    from gi.repository import GLib

    def new_installation():
        instance = Flatpak.Installation.new_for_path(Gio.File.new_for_path(str(root)), False, None)
        require(instance.drop_caches(None), 'cannot drop installation caches')
        return instance

    def installed_commits(instance):
        result = {ref.format_ref(): (ref.get_origin(), ref.get_commit())
                  for ref in instance.list_installed_refs(None)}
        require(all(valid_ref(ref, arch) and origin == remote and re.fullmatch(r'[0-9a-f]{64}', commit or '')
                    for ref, (origin, commit) in result.items()), 'unexpected installed ref or origin')
        return result

    before = installed_commits(new_installation())

    def attempt(alternate=False, expected_plan=None):
        check_remote(root, remote, url, keyhash, fallback, alternate)
        installation = new_installation()
        require(installed_commits(installation) == before, 'installed state changed before transport attempt')
        transaction = Flatpak.Transaction.new_for_installation(installation, None)
        transaction.set_no_interaction(True)
        transaction.set_disable_static_deltas(True)
        transaction.set_default_arch(arch)
        plan = None
        missing = None

        # Base class only: never invoke the CLI's authenticator installer.
        for signal in ('install-authenticator', 'add-new-remote', 'basic-auth-start', 'webflow-start'):
            transaction.connect(signal, lambda *_args, name=signal: deny(name))

        def check_operations(tx, resolved=False):
            nonlocal plan
            try:
                check_remote(root, remote, url, keyhash, fallback, alternate)
                current = {}
                for op in tx.get_operations():
                    ref, commit, kind = op.get_ref(), op.get_commit(), op.get_operation_type()
                    require(op.get_remote() == remote and valid_ref(ref, arch), 'unreviewed remote operation')
                    require(kind in (Flatpak.TransactionOperationType.INSTALL,
                                     Flatpak.TransactionOperationType.UPDATE), 'unreviewed operation type')
                    require(not op.get_requires_authentication(), 'unexpected authentication request')
                    if resolved and fallback:
                        require(ref not in current and re.fullmatch(r'[0-9a-f]{64}', commit or ''), 'invalid resolved commit plan')
                        current[ref] = (commit, kind)
                if resolved and fallback:
                    require(plan is None or plan == current, 'transaction plan changed')
                    if alternate:
                        require(current == expected_plan, 'retry plan changed')
                        print('CONTENT_PLAN_ORACLE: identical signed primary commit plan', flush=True)
                    plan = current
                return True
            except Exception as exc:
                deny(str(exc))

        def operation_error(_tx, op, error, _details):
            nonlocal missing
            # False aborts the transaction. Only the typed exact 404 on an
            # ordinary primary object can authorize one subsequent attempt.
            if (fallback and not alternate and plan is not None and op.get_ref() in plan
                    and error.matches(Gio.io_error_quark(), Gio.IOErrorEnum.NOT_FOUND)
                    and primary_missing_object(error.message, remote, url, op.get_ref())):
                missing = error.message
            else:
                missing = None
            return False

        transaction.connect('ready-pre-auth', check_operations)
        transaction.connect('ready', lambda tx: check_operations(tx, True))
        transaction.connect('operation-error', operation_error)
        for ref in refs:
            if action == 'install' and ref not in before:
                require(transaction.add_install(remote, ref, None), 'cannot queue install')
            else:
                require(ref in before, 'requested update is not installed')
                require(transaction.add_update(ref, None, None), 'cannot queue update')
        try:
            require(transaction.run(None), 'transaction failed')
        except GLib.Error as exc:
            if (missing is None or exc.message != f'Aborted due to failure ({missing})'
                    or not plan):
                raise
            check_remote(root, remote, url, keyhash, fallback, alternate)
            # Flatpak operations are individually atomic, not collectively
            # atomic. Never retry a partially deployed plan.
            require(installed_commits(new_installation()) == before, 'primary failure partially deployed runtime refs')
            print('CONTENT_RETRY_ORACLE: typed primary ordinary-object HTTP 404; no deployment', flush=True)
            return plan
        check_remote(root, remote, url, keyhash, fallback, alternate)
        after = installed_commits(new_installation())
        require(all(ref in after for ref in refs), 'requested runtime missing')
        if fallback:
            require(plan is not None, 'missing resolved commit plan')
            expected = dict(before)
            expected.update({ref: (remote, commit) for ref, (commit, _kind) in plan.items()})
            require(after == expected, 'deployed commit plan differs from signed resolution')
        return None

    plan = attempt()
    if plan is not None:
        # Do not use OSTree's in-request mirrorlist retry: v2026.7 appends
        # successful mirror data to a failed primary response body. Use a
        # fresh transaction and fetcher, with primary summary/signature URL
        # unchanged, exactly one alternate content URL, and no new authority.
        key = f'remote "{remote}".contenturl'
        set_config(root, key, fallback)
        try:
            require(attempt(True, plan) is None, 'unexpected additional transport retry')
        finally:
            set_config(root, key)
            check_remote(root, remote, url, keyhash, fallback)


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
