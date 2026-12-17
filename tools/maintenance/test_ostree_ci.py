# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline maintenance observation tests; no release admission or network."""
import unittest

import ostree_ci as c


def good(path, pages=False):
    if 'security-advisories?' in path:
        repo = path.split('/security-advisories')[0].removeprefix('repos/')
        return [[{'ghsa_id': x, 'updated_at': '2026-12-15T12:00:00Z'} for x in sorted(c.REQUIRED[repo])]]
    if path.endswith('/releases/latest'):
        return {'tag_name': c.TAG}
    if '/git/ref/tags/' in path:
        return {'object': {'type': 'tag', 'sha': c.TAG_OID}}
    return {'tag_name': c.TAG, 'immutable': True, 'assets': [
        {'name': c.ASSET, 'digest': c.DIGEST,
         'browser_download_url': f'https://github.com/{c.REPO}/releases/download/{c.TAG}/{c.ASSET}'}]}


class OSTreeCIObservation(unittest.TestCase):
    def observe(self, fetch=good, stable='2026.4', flatpak='1.18.6', builder='1.4.12'):
        results, unavailable = c.observe(stable, flatpak, builder, fetch)
        return {r['key']: r['status'] for r in results}, unavailable

    def test_healthy_observation_not_admission(self):
        result, unavailable = self.observe()
        self.assertFalse(unavailable)
        self.assertEqual(len(result), 6)
        self.assertEqual(set(result.values()), {'pass'})

    def test_release_drift_and_retirement_distinct(self):
        def newer(path, pages=False):
            return {'tag_name': 'v2026.8'} if path.endswith('/releases/latest') else good(path, pages)
        result, unavailable = self.observe(newer, stable='2026.7')
        self.assertFalse(unavailable)
        self.assertEqual(result['ostree-ci-source'], 'pass')
        self.assertEqual(result['ostree-ci-drift'], 'fail')
        self.assertEqual(result['ostree-ci-retirement'], 'fail')
        self.assertEqual(result['ostree-ci-advisories'], 'pass')

    def test_changed_hash_or_tag_fails_closed(self):
        for field in ('digest', 'tag'):
            def wrong(path, pages=False):
                value = good(path, pages)
                if field == 'digest' and '/releases/tags/' in path:
                    value['assets'][0]['digest'] = 'sha256:' + '0' * 64
                if field == 'tag' and '/git/ref/tags/' in path:
                    value['object']['sha'] = '0' * 40
                return value
            result, unavailable = self.observe(wrong)
            self.assertTrue(unavailable)
            self.assertEqual(result['ostree-ci-source'], 'fail')
            self.assertNotIn('ostree-ci-drift', result)

    def test_changed_advisory_requires_review(self):
        def changed(path, pages=False):
            value = good(path, pages)
            if pages:
                value[0][0]['updated_at'] = '2026-12-16T00:00:00Z'
            return value
        result, unavailable = self.observe(changed)
        self.assertFalse(unavailable)
        self.assertEqual(result['ostree-ci-advisories'], 'fail')

    def test_missing_advisory_or_unavailable_fails_closed(self):
        for missing in (True, False):
            def broken(path, pages=False):
                if pages:
                    if missing:
                        return [[]]
                    raise OSError('unavailable')
                return good(path, pages)
            result, unavailable = self.observe(broken)
            self.assertTrue(unavailable)
            self.assertEqual(result['ostree-ci-advisories'], 'fail')

    def test_executable_floors_and_malformed_versions(self):
        result, unavailable = self.observe(flatpak='1.18.4')
        self.assertFalse(unavailable)
        self.assertEqual(result['ostree-ci-fedora-floors'], 'fail')
        result, unavailable = self.observe(flatpak='1.18.8')
        self.assertFalse(unavailable)
        self.assertEqual(result['ostree-ci-fedora-floors'], 'pass')
        self.assertEqual(result['ostree-ci-flatpak-behavior'], 'fail')
        result, unavailable = self.observe(builder='')
        self.assertTrue(unavailable)
        self.assertEqual(result['ostree-ci-fedora-floors'], 'fail')
        self.assertNotIn('ostree-ci-retirement', result)


if __name__ == '__main__':
    unittest.main()
