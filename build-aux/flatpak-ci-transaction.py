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
import tempfile
import time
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
RETRY_SELECTOR = 'FLATPAK_CI_RETRY_OBJECT'


def validate_content_fallback(remote, url, fallback):
    if remote == 'flathub':
        require(url == PRIMARY_URL and fallback == FALLBACK_URL, 'unreviewed content transport')
    else:
        require(remote == 'fixture' and re.fullmatch(r'https?://127\.0\.0\.1:[1-9][0-9]{0,4}/primary/', url)
                and fallback == url.replace('/primary/', '/mirror/'), 'unreviewed content transport')


def primary_missing_object(message, remote, url, ref):
    # The pinned OSTree/Flatpak English diagnostic must identify precisely an
    # ordinary content object on the primary. No metadata/auth/parse retry.
    match = re.fullmatch(
        rf'While pulling {re.escape(ref)} from remote {re.escape(remote)}: '
        rf'While fetching {re.escape(url)}(objects/[0-9a-f]{{2}}/[0-9a-f]{{62}}\.filez): '
        r'Server returned HTTP 404', message)
    return match.group(1) if match else None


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
        validate_content_fallback(remote, url, fallback)
        require('contenturl' not in settings, 'unexpected alternate content URL')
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


def register_remote(root, remote, url, key):
    # Flatpak's remote-add CLI retrieves extra metadata immediately. Use the
    # local-only base API so the first network resolution is inside the guard.
    require(os.geteuid() == 0 and root.is_absolute() and root.is_dir()
            and not root.is_symlink() and not any(root.iterdir()), 'expected empty isolated installation')
    if remote == 'flathub':
        require(url == PRIMARY_URL, 'unexpected remote URL')
    else:
        require(remote == 'fixture' and re.fullmatch(r'https?://127\.0\.0\.1:[1-9][0-9]{0,4}/primary/', url),
                'unexpected fixture URL')
    require(key.is_file() and not key.is_symlink() and 0 < key.stat().st_size <= 65536, 'invalid local signing key')
    import gi
    gi.require_version('Flatpak', '1.0')
    from gi.repository import Flatpak, Gio, GLib
    os.environ['DBUS_SESSION_BUS_ADDRESS'] = f'unix:path={root / "forbidden-authenticator-bus"}'
    installation = Flatpak.Installation.new_for_path(Gio.File.new_for_path(str(root)), False, None)
    entry = Flatpak.Remote.new(remote)
    entry.set_url(url)
    entry.set_gpg_verify(True)
    entry.set_gpg_key(GLib.Bytes.new(key.read_bytes()))
    require(installation.add_remote(entry, False, None), 'cannot register local remote')


def configure_content(root, remote, url, keyhash, fallback):
    require(root.is_absolute() and root.is_dir() and not root.is_symlink(), 'invalid isolated installation')
    require(remote in ('flathub', 'fixture') and re.fullmatch(r'[0-9a-f]{64}', keyhash), 'invalid remote or keyring hash')
    check_remote(root, remote, url, keyhash)
    validate_content_fallback(remote, url, fallback)
    set_config(root, 'core.min-free-space-size', '10GB')
    for name in ('ci-home', 'ci-tmp', 'ci-runtime'):
        (root / name).mkdir(mode=0o700)
    check_remote(root, remote, url, keyhash, fallback)


def set_config(root, key, value=None):
    args = ['/usr/bin/ostree', f'--repo={root / "repo"}', 'config']
    args += ['unset', key] if value is None else ['set', key, value]
    subprocess.run(args, check=True, timeout=15)


def check_limits():
    fields = dict(line.split(':', 1) for line in Path('/proc/self/status').read_text().splitlines() if ':' in line)
    for key in ('CapEff', 'CapPrm', 'CapBnd', 'CapInh', 'CapAmb'):
        require(int(fields[key].strip(), 16) == 0, f'content process retains capabilities: {key}')
    require(fields['NoNewPrivs'].strip() == '1', 'no-new-privileges not enforced')
    for kind, bound in ((resource.RLIMIT_AS, ADDRESS_LIMIT), (resource.RLIMIT_FSIZE, FILE_LIMIT),
                        (resource.RLIMIT_CPU, CPU_LIMIT)):
        require(resource.getrlimit(kind) == (bound, bound), 'unexpected content process resource limit')
    require(not any(key in os.environ for key in ('GH_TOKEN', 'GITHUB_TOKEN', 'ACTIONS_RUNTIME_TOKEN',
                                                  'HTTP_PROXY', 'HTTPS_PROXY', 'ALL_PROXY')),
            'unexpected content process credentials or proxy')
    print('CONTENT_LIMIT_ORACLE: no capabilities, no new privileges, bounded address space/file/CPU', flush=True)


def check_isolation(root):
    require(root == Path('/installation'), 'unexpected sandbox installation path')
    for namespace in ('mnt', 'pid', 'ipc'):
        require(os.readlink(f'/proc/self/ns/{namespace}') != os.environ[f'FLATPAK_CI_HOST_{namespace.upper()}_NS'],
                f'host {namespace} namespace retained')
    for path in ('/', '/usr', '/etc', '/proc', '/transaction.py'):
        require(os.statvfs(path).f_flag & os.ST_RDONLY, f'writable sandbox input: {path}')
    for path in ('/var/run/docker.sock', '/run/docker.sock', '/__w', '/__t', '/github', '/root',
                 os.environ['FLATPAK_CI_OUTSIDE_CANARY'], os.environ.get('FLATPAK_CI_HOST_WORKSPACE'),
                 os.environ.get('FLATPAK_CI_HOST_TEMP')):
        require(not path or not os.path.lexists(path), 'unexpected host path in content sandbox')
    for directory in (root, Path(os.environ['HOME']), Path('/tmp')):
        with tempfile.TemporaryFile(dir=directory) as probe:
            probe.write(b'isolated write probe')
    print('CONTENT_ISOLATION_ORACLE: private mount/PID/IPC namespaces, read-only inputs, isolated writable paths', flush=True)


def authoritative_commits(installation, remote, refs):
    # Unlike a transaction's optional lookup, this public API requires a
    # successful online signed summary/index resolution. The caller supplies
    # a fresh Installation with its in-memory caches dropped.
    try:
        listed = installation.list_remote_refs_sync(remote, None)
    except Exception as exc:
        raise PolicyError(f'authoritative remote resolution failed: {exc}') from exc
    commits = {}
    for ref in listed:
        name = ref.format_ref()
        if name in refs:
            commit = ref.get_commit()
            require(name not in commits and ref.get_remote_name() == remote
                    and re.fullmatch(r'[0-9a-f]{64}', commit or ''), 'invalid authoritative runtime ref')
            commits[name] = commit
    require(set(commits) == set(refs), 'authoritative remote resolution omitted requested runtime')
    return commits


def check_authoritative_plan(authority, operations, before, remote):
    for ref, commit in authority.items():
        if ref in operations:
            require(operations[ref][0] == commit, 'operation differs from authoritative runtime commit')
        else:
            require(before.get(ref) == (remote, commit), 'omitted runtime is not an authoritative no-op')


def deny(reason):
    # Python exceptions from GObject callbacks can be logged and swallowed by
    # PyGObject. Terminate this disposable transaction process instead.
    print(f'REMOTE_POLICY_REJECTED: {reason}', file=sys.stderr, flush=True)
    os._exit(78)


def reject_inherited_selector():
    require(RETRY_SELECTOR not in os.environ, 'inherited retry object selector')


def run(action, remote, refs):
    reject_inherited_selector()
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
        check_isolation(root)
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
        reject_inherited_selector()
        check_remote(root, remote, url, keyhash, fallback)
        started = time.monotonic()
        last_report = started - 30
        route = 'alternate' if alternate else 'primary'
        if fallback:
            print(f'CONTENT_ATTEMPT: {action} {route}', flush=True)
        authority = authoritative_commits(new_installation(), remote, refs) if fallback else None
        if alternate:
            require(authority == expected_plan[1], 'retry plan changed')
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
                check_remote(root, remote, url, keyhash, fallback)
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
                    check_authoritative_plan(authority, current, before, remote)
                    require(plan is None or plan == current, 'transaction plan changed')
                    if alternate:
                        require(current == expected_plan[0], 'retry plan changed')
                        print('CONTENT_PLAN_ORACLE: identical signed primary commit plan', flush=True)
                        # Only the ready signal, after exact signed-plan
                        # equality, can arm the retry's one object selector.
                        selected = expected_plan[2]
                        require(os.environ.get(RETRY_SELECTOR) in (None, selected), 'retry selector changed')
                        os.environ[RETRY_SELECTOR] = selected
                    plan = current
                return True
            except Exception as exc:
                deny(str(exc))

        def operation_error(_tx, op, error, _details):
            nonlocal missing
            # False aborts the transaction. Only the typed exact 404 on an
            # ordinary primary object can authorize one subsequent attempt.
            missing = None
            if (fallback and not alternate and plan is not None and op.get_ref() in plan
                    and error.matches(Gio.io_error_quark(), Gio.IOErrorEnum.NOT_FOUND)):
                path = primary_missing_object(error.message, remote, url, op.get_ref())
                if path:
                    missing = (error.message, path)
            return False

        def new_operation(_tx, op, progress):
            ref = op.get_ref()
            def report(p):
                nonlocal last_report
                now = time.monotonic()
                if now - last_report >= 15:
                    last_report = now
                    print(f'CONTENT_PROGRESS: {route} {ref} elapsed={int(now - started)}s '
                          f'bytes={p.get_bytes_transferred()} percent={p.get_progress()} '
                          f'estimating={int(p.get_is_estimating())}', flush=True)
            progress.set_update_frequency(1000)
            progress.connect('changed', report)
            report(progress)

        transaction.connect('ready-pre-auth', check_operations)
        transaction.connect('ready', lambda tx: check_operations(tx, True))
        transaction.connect('operation-error', operation_error)
        if fallback:
            transaction.connect('new-operation', new_operation)
        for ref in refs:
            if action == 'install' and ref not in before:
                require(transaction.add_install(remote, ref, None), 'cannot queue install')
            else:
                require(ref in before, 'requested update is not installed')
                require(transaction.add_update(ref, None, None), 'cannot queue update')
        try:
            try:
                require(transaction.run(None), 'transaction failed')
            finally:
                if alternate:
                    os.environ.pop(RETRY_SELECTOR, None)
        except GLib.Error as exc:
            if (missing is None or exc.message != f'Aborted due to failure ({missing[0]})'
                    or not plan):
                raise
            check_remote(root, remote, url, keyhash, fallback)
            # Flatpak operations are individually atomic, not collectively
            # atomic. Never retry a partially deployed plan.
            require(installed_commits(new_installation()) == before, 'primary failure partially deployed runtime refs')
            print('CONTENT_RETRY_ORACLE: typed primary ordinary-object HTTP 404; no deployment', flush=True)
            print(f'CONTENT_RETRY_OBJECT: {missing[0]}', flush=True)
            return plan, authority, missing[1]
        reject_inherited_selector()
        check_remote(root, remote, url, keyhash, fallback)
        after = installed_commits(new_installation())
        require(all(ref in after for ref in refs), 'requested runtime missing')
        if fallback:
            require(plan is not None, 'missing resolved commit plan')
            expected = dict(before)
            expected.update({ref: (remote, commit) for ref, (commit, _kind) in plan.items()})
            require(after == expected, 'deployed commit plan differs from signed resolution')
            require(authoritative_commits(new_installation(), remote, refs) == authority,
                    'authoritative runtime commits changed during transaction')
            require(all(after.get(ref) == (remote, commit) for ref, commit in authority.items()),
                    'installed runtime differs from authoritative commit')
            print('CONTENT_AUTHORITY_ORACLE: all requested refs resolved online and match installed commits', flush=True)
        return None

    plan = attempt()
    if plan is not None:
        # Do not use OSTree's in-request mirrorlist retry: v2026.7 appends
        # successful mirror data to a failed primary response body. Use a
        # fresh transaction and fetcher. Keep the primary configuration
        # unchanged, and arm only the exact failed filez after ready-plan
        # equality. No broad contenturl switch or additional retry.
        require(attempt(True, plan) is None, 'unexpected additional transport retry')
        reject_inherited_selector()
        check_remote(root, remote, url, keyhash, fallback)

    if fallback:
        # Only report success after deployment, authority comparison and
        # restoration of the primary-only configuration have all succeeded.
        check_remote(root, remote, url, keyhash, fallback)
        route = 'alternate' if plan is not None else 'primary'
        for ref, (origin, commit) in sorted(installed_commits(new_installation()).items()):
            print(f'CONTENT_COMMIT: {action} {origin} {ref} {commit}', flush=True)
        print(f'CONTENT_ROUTE_ORACLE: {action} {route}; primary-only configuration restored', flush=True)


def verify_primary(root, remote, url, keyhash, fallback):
    # Offline final handoff check. No transaction or remote metadata access.
    reject_inherited_selector()
    require(os.geteuid() == 0 and root.is_absolute() and root.is_dir()
            and not root.is_symlink(), 'invalid isolated installation')
    require(remote == 'flathub' and fallback == FALLBACK_URL
            and re.fullmatch(r'[0-9a-f]{64}', keyhash)
            and 'FLATPAK_CI_FIXTURE_CA' not in os.environ, 'invalid production content transport')
    check_remote(root, remote, url, keyhash, fallback)
    print('CONTENT_PRIMARY_ORACLE: verified official primary-only configuration before build', flush=True)


if __name__ == '__main__':
    try:
        reject_inherited_selector()
        if sys.argv[1] == 'register-remote' and len(sys.argv) == 4:
            register_remote(Path(os.environ['FLATPAK_SYSTEM_DIR']), sys.argv[2],
                            os.environ['FLATPAK_CI_REMOTE_URL'], Path(sys.argv[3]))
        elif sys.argv[1] == 'configure-content' and len(sys.argv) == 4:
            require(os.geteuid() == 0, 'wrong CI installation scope')
            configure_content(Path(os.environ['FLATPAK_SYSTEM_DIR']), sys.argv[2],
                              os.environ['FLATPAK_CI_REMOTE_URL'], os.environ['FLATPAK_CI_KEYRING_SHA256'], sys.argv[3])
        elif sys.argv[1] == 'verify-primary' and len(sys.argv) == 3:
            verify_primary(Path(os.environ['FLATPAK_SYSTEM_DIR']), sys.argv[2],
                           os.environ['FLATPAK_CI_REMOTE_URL'], os.environ['FLATPAK_CI_KEYRING_SHA256'],
                           os.environ['FLATPAK_CI_CONTENT_FALLBACK'])
        else:
            run(sys.argv[1], sys.argv[2], sys.argv[3:])
    except Exception as exc:
        print(f'REMOTE_POLICY_REJECTED: {exc}', file=sys.stderr)
        sys.exit(78)
