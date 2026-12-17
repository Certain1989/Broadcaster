# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline command-contract tests for the explicit Flatpak CI route."""
import json
import os
import platform
import shlex
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
APP = 'io.github.Certain1989.Broadcaster'
ARCH = platform.machine()
FAKE = r'''#!/bin/sh
name=${0##*/}
printf '%s' "$name" >> "$COMMAND_LOG"
for arg in "$@"; do printf '\t%s' "$arg" >> "$COMMAND_LOG"; done
printf '\n' >> "$COMMAND_LOG"
case "$name" in
  id) echo 0 ;;
  mktemp) mkdir "$TEST_ROOT/fresh-installation"; echo "$TEST_ROOT/fresh-installation" ;;
  ostree) echo true ;;
  flatpak)
    case "$1:$3" in
      info:--show-metadata) printf '[Extension org.freedesktop.Sdk.Extension]\nversion=%s\n' "${EXTENSION_BRANCH:-26.08}" ;;
      info:--show-commit) printf '%064d\n' 0 ;;
      build-bundle:*) printf 'fixture bundle\n' > "$3" ;;
    esac ;;
  dbus-run-session) export DBUS_SESSION_BUS_ADDRESS=unix:path=/fixture-bus; shift; exec "$@" ;;
  xvfb-run) export DISPLAY=:99; shift; exec "$@" ;;
  flatpak-builder) for last in "$@"; do :; done; cp "$last" "$GENERATED_MANIFEST" ;;
  curl) printf 200 ;;
  python3)
    case "$1" in
      */flatpak-ci-flathub.py)
        case "$2" in
          descriptor) echo https://dl.flathub.org/repo/ ;;
          keyring) printf '%064d\n' 0 ;;
          *) exit 2 ;;
        esac ;;
      */flatpak-ci-transaction.py)
        [ "$2" != "${FAIL_TRANSACTION:-}" ] || exit 78
        [ "${4:-}" != "${FAIL_TRANSACTION_REF:-not-a-ref}" ] || exit 78
        exit 0 ;;
      *) exec "$REAL_PYTHON" "$@" ;;
    esac ;;
esac
'''


class FlatpakCIContractTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        for name in ('flatpak', 'ostree', 'id', 'mktemp', 'dbus-run-session', 'xvfb-run', 'flatpak-builder', 'python3', 'curl'):
            p = self.bin / name
            p.write_text(FAKE)
            p.chmod(0o755)
        self.log = self.root / 'commands'
        self.log.touch()
        self.env = dict(os.environ, PATH=str(self.bin) + os.pathsep + os.environ['PATH'],
                        COMMAND_LOG=str(self.log), TEST_ROOT=str(self.root),
                        REAL_PYTHON=shutil.which('python3'), FLATPAK_CI_REMOTE='flathub',
                        GITHUB_ENV=str(self.root / 'env'), GITHUB_SHA='b' * 40,
                        GENERATED_MANIFEST=str(self.root / 'generated.json'))
        shutil.copytree(ROOT / 'build-aux', self.root / 'build-aux')
        self.manifest = f'build-aux/{APP}.json'

    def run_script(self, *args, good=True):
        p = subprocess.run(['bash', *args], cwd=self.root, env=self.env,
                           text=True, capture_output=True, timeout=30)
        if good:
            self.assertEqual(p.returncode, 0, p.stdout + p.stderr)
        else:
            self.assertNotEqual(p.returncode, 0, p.stdout + p.stderr)
        return p

    def commands(self):
        return [line.split("\t") for line in self.log.read_text().splitlines()]

    def test_explicit_transactions_and_invalid_inputs(self):
        helper = 'source build-aux/flatpak-ci-transactions.sh; '
        ref = f'runtime/org.gnome.Sdk/{ARCH}/51'
        self.run_script('-c', helper + f'flatpak_ci_install flathub {ref}; flatpak_ci_update {ref}')
        script = str(self.root / 'build-aux/flatpak-ci-transaction.py')
        self.assertEqual(self.commands(), [['python3', script, 'install', 'flathub', ref],
                                           ['python3', script, 'update', 'flathub', ref]])
        for invocation in ('flatpak_ci_update', 'flatpak_ci_update --appstream',
                           'flatpak_ci_install --no-gpg-verify',
                           'flatpak_ci_install flathub', 'flatpak_ci_update org.gnome.Sdk//51',
                           'flatpak_ci_update runtime/org.gnome.Sdk/i686/51'):
            self.run_script('-c', helper + invocation, good=False)
        self.assertEqual(len(self.commands()), 2)

    def test_guarded_wall_budget_only_for_exact_real_rust_install(self):
        # Inspect the actual launcher arguments, not a native sandbox run.
        # The timeout stub returns 124 to check failure propagation as well.
        (self.bin / 'mktemp').unlink()
        installation = self.root / 'system'
        installation.mkdir()
        for name in ('ci-home', 'ci-tmp', 'ci-runtime'):
            (installation / name).mkdir()
        (installation / 'ci-fixture-ca.pem').touch()
        self.env.update(FLATPAK_SYSTEM_DIR=str(installation),
                        FLATPAK_CI_REMOTE_URL='https://dl.flathub.org/repo/',
                        FLATPAK_CI_CONTENT_FALLBACK='https://mirrors.ustc.edu.cn/flathub/',
                        FLATPAK_CI_KEYRING_SHA256='a' * 64)
        ext = f'runtime/org.freedesktop.Sdk.Extension.rust-stable/{ARCH}/26.08'
        sdk = f'runtime/org.gnome.Sdk/{ARCH}/51'
        command = ('source build-aux/flatpak-ci-transactions.sh; '
                   'timeout() { printf "%s\\n" "$@"; return 124; }; flatpak_ci_run "$@"')
        for args, changes, duration in (
                (['install', 'flathub', ext], {}, 900),
                (['install', 'flathub', sdk], {}, 600),
                (['install', 'flathub', ext, sdk], {}, 600),
                (['update', 'flathub', ext], {}, 600),
                (['install', 'flathub'], {}, 600),
                (['install', 'flathub', ext.replace('/26.08', '/other')], {}, 600),
                (['install', 'flathub', ext.replace(f'/{ARCH}/', '/i686/')], {}, 600),
                (['install', 'fixture', ext], {}, 600),
                (['install', 'flathub', ext], {'FLATPAK_CI_FIXTURE_CA': ''}, 600),
                (['install', 'flathub', ext], {'FLATPAK_CI_CONTENT_FALLBACK': 'https://other.invalid/'}, 600),
                (['install', 'flathub', ext], {'FLATPAK_CI_REMOTE_URL': 'https://127.0.0.1:12345/primary/',
                                               'FLATPAK_CI_CONTENT_FALLBACK': 'https://127.0.0.1:12345/mirror/'}, 600)):
            with self.subTest(args=args, changes=changes):
                env = dict(self.env, **changes, wall='9999', FLATPAK_CI_TIMEOUT='9999')
                result = subprocess.run(['bash', '-c', command, 'test', *args], cwd=self.root,
                                        env=env, text=True, capture_output=True, timeout=10)
                self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
                lines = result.stdout.splitlines()
                self.assertEqual(lines[:3], [f'CONTENT_WALL_BUDGET: {duration}s',
                                             '--kill-after=10s', f'{duration}s'])
                for limit in ('--cpu=600:600', '--as=6442450944:6442450944',
                              '--fsize=2147483648:2147483648', '--no-new-privs'):
                    self.assertIn(limit, lines)
                self.assertEqual(lines[-len(args):], args)
        self.assertFalse(list(self.root.glob('ci-outside-*')))

    def stub_guarded_acquisition(self):
        # Caller contract only: actual bwrap, policy, and TLS transactions are
        # exercised separately by the native Fedora preflight. Replace just
        # the sandbox launcher in this disposable copy, not the shared caller.
        with (self.root / 'build-aux/flatpak-ci-transactions.sh').open('a') as f:
            f.write("\nflatpak_ci_run() {\n"
                    "  [[ $FLATPAK_CI_CONTENT_FALLBACK == https://mirrors.ustc.edu.cn/flathub/ ]] || return 78\n"
                    "  [[ ! -v FLATPAK_CI_FIXTURE_CA ]] || return 78\n"
                    '  python3 "$flatpak_ci_helper" "$@"\n}\n')

    def test_runtime_preparation_explicit_sdk_extension(self):
        self.stub_guarded_acquisition()
        for manifest in (self.manifest, f'build-aux/{APP}.Devel.json'):
            self.log.write_text('')
            env_file = self.root / 'env'
            env_file.unlink(missing_ok=True)
            shutil.rmtree(self.root / 'fresh-installation', ignore_errors=True)
            self.run_script('build-aux/prepare-flatpak-runtime-ci.sh', manifest)
            commands = self.commands()
            cmds = [x for x in commands if x[0] == 'python3' and x[1].endswith('/flatpak-ci-transaction.py')]
            sdk = f'runtime/org.gnome.Sdk/{ARCH}/51'
            platform_ref = f'runtime/org.gnome.Platform/{ARCH}/51'
            ext = f'runtime/org.freedesktop.Sdk.Extension.rust-stable/{ARCH}/26.08'
            script = str(self.root / 'build-aux/flatpak-ci-transaction.py')
            self.assertEqual(cmds, [['python3', script, 'register-remote', 'flathub', str(self.root / 'fresh-installation/flathub.gpg')],
                                    ['python3', script, 'configure-content', 'flathub', 'https://mirrors.ustc.edu.cn/flathub/'],
                                    ['python3', script, 'install', 'flathub', sdk, platform_ref],
                                    ['python3', script, 'install', 'flathub', ext],
                                    ['python3', script, 'update', 'flathub', sdk, platform_ref, ext],
                                    ['python3', script, 'verify-primary', 'flathub']])
            keyring_index = next(i for i, c in enumerate(commands) if c[0] == 'python3' and len(c) > 2 and c[1].endswith('/flatpak-ci-flathub.py') and c[2] == 'keyring')
            self.assertLess(commands.index(cmds[0]), keyring_index)
            self.assertLess(keyring_index, commands.index(cmds[1]))
            self.assertIn('FLATPAK_SYSTEM_DIR=', env_file.read_text())
            self.assertNotIn('FLATPAK_CI_CONTENT_FALLBACK', env_file.read_text())

    def test_runtime_preparation_fails_closed(self):
        self.stub_guarded_acquisition()
        for fail, ref, expected in (
                ('register-remote', None, ['register-remote']),
                ('configure-content', None, ['register-remote', 'configure-content']),
                ('install', None, ['register-remote', 'configure-content', 'install']),
                (None, f'runtime/org.freedesktop.Sdk.Extension.rust-stable/{ARCH}/26.08',
                 ['register-remote', 'configure-content', 'install', 'install']),
                ('update', None, ['register-remote', 'configure-content', 'install', 'install', 'update']),
                ('verify-primary', None, ['register-remote', 'configure-content', 'install', 'install', 'update', 'verify-primary'])):
            self.log.write_text('')
            shutil.rmtree(self.root / 'fresh-installation', ignore_errors=True)
            self.env.pop('FAIL_TRANSACTION', None)
            self.env.pop('FAIL_TRANSACTION_REF', None)
            if fail:
                self.env['FAIL_TRANSACTION'] = fail
            if ref:
                self.env['FAIL_TRANSACTION_REF'] = ref
            self.run_script('build-aux/prepare-flatpak-runtime-ci.sh', self.manifest, good=False)
            self.assertEqual([x[2] for x in self.commands() if x[0] == 'python3' and x[1].endswith('/flatpak-ci-transaction.py')], expected)
            self.assertFalse((self.root / 'env').exists())

    def test_runtime_preparation_rejects_inherited_transport(self):
        for key in ('FLATPAK_CI_FIXTURE_CA', 'FLATPAK_CI_CONTENT_FALLBACK', 'FLATPAK_CI_RETRY_OBJECT'):
            self.env[key] = 'unreviewed'
            self.run_script('build-aux/prepare-flatpak-runtime-ci.sh', self.manifest, good=False)
            self.assertFalse(any(c[0] in ('python3', 'curl', 'flatpak') for c in self.commands()))
            self.env.pop(key)

    def test_changed_manifest_rejected_before_remote_operations(self):
        p = self.root / self.manifest
        m = json.loads(p.read_text())
        m['sdk-extensions'].append('org.example.Unreviewed')
        p.write_text(json.dumps(m))
        self.run_script('build-aux/prepare-flatpak-runtime-ci.sh', self.manifest, good=False)
        self.assertFalse(any(c[0] == 'flatpak' for c in self.commands()))

    def test_unstable_extension_rejected(self):
        self.stub_guarded_acquisition()
        self.env['EXTENSION_BRANCH'] = 'beta'
        self.run_script('build-aux/prepare-flatpak-runtime-ci.sh', self.manifest, good=False)
        self.assertFalse(any('beta' in arg for c in self.commands() if c[0] == 'python3' and c[1].endswith('/flatpak-ci-transaction.py') for arg in c[2:]))
        self.assertFalse((self.root / 'env').exists())

    def test_preparation_fails_closed_before_remote_operations(self):
        # Execute the real shared gate with disposable stage/identity stubs.
        git = self.bin / 'git'
        git.write_text('#!/bin/sh\ncase "$1" in config) exit 0 ;; rev-parse) echo "$TEST_CHECKOUT_SHA" ;; *) exit 2 ;; esac\n')
        git.chmod(0o755)
        stage_log = self.root / 'stages'
        rpm_dir = self.root / 'rpms'
        rpm_dir.mkdir()
        self.env.update(GITHUB_WORKSPACE=str(self.root), ARCH=ARCH,
                        RPM_DIR=str(rpm_dir), TEST_CHECKOUT_SHA=self.env['GITHUB_SHA'],
                        STAGE_LOG=str(stage_log))
        stages = ['prepare-fedora-flatpak-host.sh', 'install-ostree-ci-rpms.sh',
                  'qualify-flatpak-sandbox.sh', 'test-ostree-content-fallback.sh']
        for name in stages[:-1]:
            (self.root / 'build-aux' / name).write_text(
                '#!/bin/sh\nname=${0##*/}\necho "$name" >> "$STAGE_LOG"\n[ "$name" != "${FAIL_STAGE:-}" ]\n')
        fixture = self.root / '.github/scripts/test-ostree-content-fallback.sh'
        fixture.parent.mkdir(parents=True)
        fixture.write_text('#!/bin/sh\nname=${0##*/}\necho "$name" >> "$STAGE_LOG"\n'
                           '[ "$name" != "${FAIL_STAGE:-}" ] || exit 1\n'
                           'for oracle in primary unchanged-update unavailable-authority fallback missing wrong-content drift wrong-signature tls-primary-downgrade tls-primary-cross tls-content-downgrade tls-content-cross tls-untrusted-cert exact-object second-missing inherited-selector; do\n'
                           '  echo "CONTENT_ORACLE: $oracle"\ndone\n')
        for profile in ('devel', 'production'):
            stage_log.write_text('')
            self.run_script('build-aux/prepare-flatpak-ci.sh', profile)
            self.assertEqual(stage_log.read_text().splitlines(), stages)
        for fail in stages:
            stage_log.write_text('')
            self.env['FAIL_STAGE'] = fail
            self.run_script('build-aux/prepare-flatpak-ci.sh', 'devel', good=False)
            self.assertEqual(stage_log.read_text().splitlines(), stages[:stages.index(fail) + 1])
        self.env.pop('FAIL_STAGE')
        for key, wrong in [('ARCH', 'wrong'), ('TEST_CHECKOUT_SHA', 'a' * 40)]:
            saved = self.env[key]
            self.env[key] = wrong
            stage_log.write_text('')
            self.run_script('build-aux/prepare-flatpak-ci.sh', 'production', good=False)
            self.assertEqual(stage_log.read_text(), '')
            self.env[key] = saved

    def test_packaged_dependency_versions_use_sdk_module_names_and_fail_closed(self):
        # Execute the real final version-reporting command with a disposable
        # pkg-config stub. Actual SDK versions are checked in packaging CI.
        command = shlex.split((self.root / 'build-aux/test-flatpak-package.sh').read_text().splitlines()[-1])
        self.assertEqual(command[:3], ['flatpak', 'build', 'flatpak_app'])
        pkgconfig = self.bin / 'pkg-config'
        pkgconfig.write_text('''#!/bin/sh
[ "$#" = 2 ] && [ "$1" = --modversion ] || exit 2
printf '%s\\n' "$2" >> "$COMMAND_LOG"
[ "$2" != "${MISSING_MODULE:-}" ] || exit 1
case "$2" in
  gtk4|libadwaita-1|openssl|libavformat|libavcodec) echo 1.0 ;;
  *) exit 1 ;;
esac
''')
        pkgconfig.chmod(0o755)
        modules = ['gtk4', 'libadwaita-1', 'openssl', 'libavformat', 'libavcodec']
        result = subprocess.run(command[3:], env=self.env, cwd=self.root,
                                capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.log.read_text().splitlines(), modules)
        for i, module in enumerate(modules):
            self.log.write_text('')
            result = subprocess.run(command[3:], env=dict(self.env, MISSING_MODULE=module),
                                    cwd=self.root, capture_output=True, text=True, timeout=10)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(self.log.read_text().splitlines(), modules[:i + 1])

    def test_direct_builder_preserves_tests_and_never_installs_dependencies(self):
        # The real script requires a fresh installation and fresh builder paths.
        system = self.root / 'system'
        system.mkdir()
        self.env['FLATPAK_SYSTEM_DIR'] = str(system)
        # Use the actual mktemp for the generated manifest, not the directory stub.
        (self.bin / 'mktemp').unlink()
        self.run_script('build-aux/build-flatpak-ci.sh', self.manifest, 'broadcaster.flatpak', ARCH)
        commands = self.commands()
        builder = next(c for c in commands if c[0] == 'flatpak-builder')
        self.assertFalse(any('--install-deps' in arg for arg in builder))
        self.assertIn('--disable-rofiles-fuse', builder)
        self.assertIn('--force-clean', builder)
        self.assertIn('--repo=repo', builder)
        self.assertEqual([c[1] for c in commands if c[0] == 'flatpak'], ['build-bundle'])
        m = json.loads((self.root / 'generated.json').read_text())
        self.assertTrue(m['modules'][-1]['run-tests'])
        self.assertEqual(m['build-options']['env']['DISPLAY'], ':99')
        self.assertEqual(m['build-options']['env']['DBUS_SESSION_BUS_ADDRESS'], 'unix:path=/fixture-bus')
        self.assertIn('--socket=x11', m['build-options']['test-args'])
        self.assertIn('--share=network', m['build-options']['test-args'])
        self.assertFalse(list((self.root / 'build-aux').glob('flatpak-ci-generated-*')))
        self.run_script('build-aux/build-flatpak-ci.sh', self.manifest, 'broadcaster.flatpak', ARCH, good=False)


if __name__ == '__main__':
    unittest.main()
