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

    def test_ref_restriction(self):
        self.assertTrue(POLICY.valid_ref('runtime/org.example.Runtime/x86_64/1', 'x86_64'))
        for ref in ('app/org.example.Authenticator/x86_64/autoinstall', 'runtime/org.example.Runtime/aarch64/1', '--appstream'):
            self.assertFalse(POLICY.valid_ref(ref, 'x86_64'))
