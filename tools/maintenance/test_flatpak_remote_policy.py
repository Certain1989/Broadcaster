# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline policy negatives complement the real signed loopback probe."""
import hashlib
import importlib.util
import tempfile
import unittest
from pathlib import Path

SPEC = importlib.util.spec_from_file_location('remote_policy', Path(__file__).resolve().parents[2] / 'build-aux/flatpak-ci-transaction.py')
POLICY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(POLICY)


class RemotePolicyTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        (self.root / 'repo').mkdir()
        self.config = self.root / 'repo/config'
        self.base = '[core]\nmode=bare-user-only\n[remote "fixture"]\nurl=http://127.0.0.1:1234\ngpg-verify=true\ngpg-verify-summary=true\n'
        self.config.write_text(self.base)
        self.keyring = self.root / 'repo/fixture.trustedkeys.gpg'
        self.keyring.write_bytes(b'fixture-public-key')
        self.keyhash = hashlib.sha256(self.keyring.read_bytes()).hexdigest()

    def check(self):
        POLICY.check_remote(self.root, 'fixture', 'http://127.0.0.1:1234', self.keyhash)

    def test_exact_remote(self):
        self.check()

    def test_unexpected_authenticator_metadata(self):
        for extra in ('xa.authenticator-name=org.example.Authenticator\n', 'xa.authenticator-install=true\n',
                      'xa.authenticator-options.foo=bar\n', 'xa.default-token-type=1\n'):
            self.config.write_text(self.base + extra)
            with self.assertRaises(POLICY.PolicyError):
                self.check()

    def test_redirect_additional_remote_and_verification(self):
        for content in (self.base.replace('127.0.0.1', 'example.invalid'),
                        self.base + '[remote "other"]\nurl=https://example.invalid\n',
                        self.base.replace('gpg-verify=true', 'gpg-verify=false'),
                        self.base.replace('gpg-verify-summary=true', 'gpg-verify-summary=false')):
            self.config.write_text(content)
            with self.assertRaises(POLICY.PolicyError):
                self.check()

    def test_changed_keyring(self):
        self.keyring.write_bytes(b'changed-public-key')
        with self.assertRaises(POLICY.PolicyError):
            self.check()

    def test_content_transport_exact_policy(self):
        primary = 'http://127.0.0.1:1234/primary/'
        fallback = 'http://127.0.0.1:1234/mirror/'
        base = self.base.replace('http://127.0.0.1:1234', primary).replace('mode=bare-user-only', 'mode=bare-user-only\nmin-free-space-size=10GB')
        self.config.write_text(base)
        POLICY.check_remote(self.root, 'fixture', primary, self.keyhash, fallback)
        alternate = base + 'contenturl=' + fallback + '\n'
        for extra in ('tls-permissive=true\n', 'metalink=https://example.invalid/\n', 'gpgkeypath=/tmp/other\n'):
            self.config.write_text(base + extra)
            with self.assertRaises(POLICY.PolicyError):
                POLICY.check_remote(self.root, 'fixture', primary, self.keyhash, fallback)
        self.config.write_text(alternate)
        with self.assertRaises(POLICY.PolicyError):
            POLICY.check_remote(self.root, 'fixture', primary, self.keyhash, fallback)
        with self.assertRaises(POLICY.PolicyError):
            POLICY.check_remote(self.root, 'fixture', primary, self.keyhash)
        self.config.write_text(alternate.replace(fallback, 'https://example.invalid/'))
        with self.assertRaises(POLICY.PolicyError):
            POLICY.check_remote(self.root, 'fixture', primary, self.keyhash, fallback)

    def test_production_handoff_requires_restored_primary(self):
        from unittest.mock import patch
        primary, alternate = POLICY.PRIMARY_URL, POLICY.FALLBACK_URL
        base = self.base.replace('http://127.0.0.1:1234', primary).replace('"fixture"', '"flathub"').replace('mode=bare-user-only', 'mode=bare-user-only\nmin-free-space-size=10GB')
        self.keyring.rename(self.root / 'repo/flathub.trustedkeys.gpg')
        self.config.write_text(base)
        with patch.object(POLICY.os, 'geteuid', return_value=0), patch.dict(POLICY.os.environ, {}, clear=True):
            POLICY.verify_primary(self.root, 'flathub', primary, self.keyhash, alternate)
            for invalid in (base + 'contenturl=' + alternate + '\n',
                            base.replace('gpg-verify-summary=true', 'gpg-verify-summary=false')):
                self.config.write_text(invalid)
                with self.assertRaises(POLICY.PolicyError):
                    POLICY.verify_primary(self.root, 'flathub', primary, self.keyhash, alternate)
            self.config.write_text(base)
            POLICY.os.environ['FLATPAK_CI_FIXTURE_CA'] = '/fixture.pem'
            with self.assertRaises(POLICY.PolicyError):
                POLICY.verify_primary(self.root, 'flathub', primary, self.keyhash, alternate)

    def test_only_named_content_transport(self):
        POLICY.validate_content_fallback('flathub', POLICY.PRIMARY_URL, POLICY.FALLBACK_URL)
        for url in ('http://mirrors.ustc.edu.cn/flathub/', 'https://example.invalid/', POLICY.FALLBACK_URL + 'other'):
            with self.assertRaises(POLICY.PolicyError):
                POLICY.validate_content_fallback('flathub', POLICY.PRIMARY_URL, url)

    def test_only_exact_primary_ordinary_404_can_retry(self):
        url = POLICY.PRIMARY_URL
        ref = 'runtime/org.example.Runtime/x86_64/1'
        path = 'objects/ab/' + 'c' * 62 + '.filez'
        message = f'While pulling {ref} from remote flathub: While fetching {url}{path}: Server returned HTTP 404'
        self.assertEqual(POLICY.primary_missing_object(message, 'flathub', url, ref), path)
        for changed in (message.replace('404', '403'), message.replace('404', '500'),
                        message.replace('.filez', '.commitmeta'), message.replace('.filez', '.commit'),
                        message.replace(url, POLICY.FALLBACK_URL), message.replace(ref, ref + '0'),
                        message.replace(path, 'summary.idx'), message.replace(path, path.upper()),
                        message.replace(path, path + '?query=1'), message + ' checksum mismatch'):
            self.assertFalse(POLICY.primary_missing_object(changed, 'flathub', url, ref))

    def test_inherited_retry_selector_rejected(self):
        from unittest.mock import patch
        with patch.dict(POLICY.os.environ, {}, clear=True):
            POLICY.reject_inherited_selector()
            for value in ('', 'objects/ab/' + 'c' * 62 + '.filez'):
                POLICY.os.environ[POLICY.RETRY_SELECTOR] = value
                with self.assertRaisesRegex(POLICY.PolicyError, 'inherited retry object selector'):
                    POLICY.run('install', 'flathub', [])

    def test_ref_restriction(self):
        self.assertTrue(POLICY.valid_ref('runtime/org.example.Runtime/x86_64/1', 'x86_64'))
        for ref in ('app/org.example.Authenticator/x86_64/autoinstall', 'runtime/org.example.Runtime/aarch64/1', '--appstream'):
            self.assertFalse(POLICY.valid_ref(ref, 'x86_64'))

    def test_explicit_authoritative_runtime_plan(self):
        ref = 'runtime/org.example.Runtime/x86_64/1'
        commit = 'a' * 64
        authority = {ref: commit}
        POLICY.check_authoritative_plan(authority, {ref: (commit, 'update')}, {}, 'fixture')
        POLICY.check_authoritative_plan(authority, {}, {ref: ('fixture', commit)}, 'fixture')
        for ops, before in (({}, {}), ({ref: ('b' * 64, 'update')}, {}),
                            ({}, {ref: ('fixture', 'b' * 64)}), ({}, {ref: ('other', commit)})):
            with self.assertRaises(POLICY.PolicyError):
                POLICY.check_authoritative_plan(authority, ops, before, 'fixture')

    def test_remote_resolution_cannot_use_installed_fallback(self):
        from unittest.mock import Mock
        ref = 'runtime/org.example.Runtime/x86_64/1'
        commit = 'a' * 64
        remote_ref = Mock()
        remote_ref.format_ref.return_value = ref
        remote_ref.get_remote_name.return_value = 'fixture'
        remote_ref.get_commit.return_value = commit
        installation = Mock()
        installation.list_remote_refs_sync.return_value = [remote_ref]
        self.assertEqual(POLICY.authoritative_commits(installation, 'fixture', [ref]), {ref: commit})
        installation.list_remote_refs_sync.assert_called_once_with('fixture', None)
        installation.list_remote_refs_sync.return_value = []
        with self.assertRaises(POLICY.PolicyError):
            POLICY.authoritative_commits(installation, 'fixture', [ref])
        installation.list_remote_refs_sync.side_effect = RuntimeError('unavailable summary')
        with self.assertRaisesRegex(POLICY.PolicyError, 'authoritative remote resolution failed'):
            POLICY.authoritative_commits(installation, 'fixture', [ref])


FLATHUB_SPEC = importlib.util.spec_from_file_location('flathub_policy', Path(__file__).resolve().parents[2] / 'build-aux/flatpak-ci-flathub.py')
FLATHUB = importlib.util.module_from_spec(FLATHUB_SPEC)
FLATHUB_SPEC.loader.exec_module(FLATHUB)


class FlathubDescriptorTests(unittest.TestCase):
    def test_exact_url_and_public_key_digest(self):
        import base64
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / 'flathub.flatpakrepo'
            key = b'synthetic-public-key-data'
            key_b64 = base64.b64encode(key).decode()
            digest = hashlib.sha256(key).hexdigest()
            text = f'[Flatpak Repo]\nUrl={FLATHUB.URL}\nGPGKey={key_b64}\n'
            path.write_text(text)
            self.assertEqual(FLATHUB.descriptor_key(path, expected_digest=digest), key)
            for changed in (text.replace(FLATHUB.URL, 'https://example.invalid/'),
                            text.replace(key_b64, 'YWJj')):
                path.write_text(changed)
                with self.assertRaises(ValueError):
                    FLATHUB.descriptor_key(path, expected_digest=digest)
