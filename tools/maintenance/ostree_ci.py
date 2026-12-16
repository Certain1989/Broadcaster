# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Read-only OSTree source and host-tool maintenance observations, not admission."""
import argparse
import datetime as dt
import json
import re
import subprocess
from pathlib import Path

REPO = 'ostreedev/ostree'
TAG = 'v2026.7'
ASSET = 'libostree-2026.7.tar.xz'
DIGEST = 'sha256:43e0295e869927edfd41e7cb9cdf5ca8f8515a6f1460af4b381f1f701168494c'
TAG_OID = '1fafaf6b518fcdaa55d205b8bd30652ce56afe9d'
# Conservative observation boundary; only a reviewed pin/assessment change may
# advance it. Same-day advisory updates require review as well.
OBSERVED_BEFORE = dt.datetime(2026, 12, 16, tzinfo=dt.timezone.utc)
REQUIRED = {
    REPO: {'GHSA-phq3-47fg-9gvv', 'GHSA-67f3-qw4m-mv3w', 'GHSA-7cgc-gp99-6jmm'},
    'flatpak/flatpak': {'GHSA-p4mw-6jfq-r82r', 'GHSA-5jrj-948r-2wx6'},
}
MAX_JSON = 8 * 1024 * 1024


def api(path, pages=False):
    args = ['gh', 'api', '--method', 'GET', '-H', 'Accept: application/vnd.github+json']
    if pages:
        args += ['--paginate', '--slurp']
    p = subprocess.run(args + [path], capture_output=True, timeout=30, check=True)
    if len(p.stdout) > MAX_JSON:
        raise ValueError('API response exceeds observation limit')
    return json.loads(p.stdout)


def item(key, title, fail, detail, kind='ci'):
    return {'key': key, 'title': title, 'status': 'fail' if fail else 'pass',
            'kind': kind, 'detail': detail}


def version(value):
    if not isinstance(value, str) or not re.fullmatch(r'\d+(?:\.\d+){1,2}', value):
        raise ValueError('Invalid executable version')
    return tuple(int(part) for part in value.split('.'))


def check_source(fetch=api):
    pinned = fetch(f'repos/{REPO}/releases/tags/{TAG}')
    assets = [a for a in pinned['assets'] if a['name'] == ASSET]
    if (pinned['tag_name'] != TAG or pinned.get('immutable') is not True
            or len(assets) != 1 or assets[0].get('digest') != DIGEST
            or assets[0].get('browser_download_url') != f'https://github.com/{REPO}/releases/download/{TAG}/{ASSET}'):
        raise ValueError('Pinned immutable release identity changed')
    tag = fetch(f'repos/{REPO}/git/ref/tags/{TAG}')
    if tag['object']['type'] != 'tag' or tag['object']['sha'] != TAG_OID:
        raise ValueError('Pinned signed tag identity changed')
    latest = fetch(f'repos/{REPO}/releases/latest')
    latest_tag = latest['tag_name']
    if not isinstance(latest_tag, str) or not re.fullmatch(r'v\d{4}\.\d+', latest_tag):
        raise ValueError('Unexpected upstream release tag')
    if version(latest_tag[1:]) < version(TAG[1:]):
        raise ValueError('Latest release older than pinned release')
    return latest_tag


def advisory_updates(fetch=api):
    changed = []
    for repo, required in REQUIRED.items():
        pages = fetch(f'repos/{repo}/security-advisories?per_page=100', pages=True)
        if not isinstance(pages, list) or not pages or len(pages) > 10:
            raise ValueError('Missing or excessive advisory pages')
        found = set()
        for page in pages:
            if not isinstance(page, list):
                raise ValueError('Malformed advisory page')
            for record in page:
                ident = record['ghsa_id']
                if not re.fullmatch(r'GHSA-[a-z0-9]{4}-[a-z0-9]{4}-[a-z0-9]{4}', ident) or ident in found:
                    raise ValueError('Invalid or duplicate advisory identity')
                found.add(ident)
                updated = dt.datetime.fromisoformat(record['updated_at'].replace('Z', '+00:00'))
                if updated.tzinfo is None:
                    raise ValueError('Advisory timestamp lacks timezone')
                if updated >= OBSERVED_BEFORE:
                    changed.append(ident)
        if not required <= found:
            raise ValueError('Required upstream advisory missing')
    return sorted(set(changed))


def observe(stable, flatpak, builder, fetch=api):
    results = []
    unavailable = False
    try:
        latest = check_source(fetch)
        results.append(item('ostree-ci-source', 'OSTree CI source identity check failed', False,
                            f'Immutable {TAG} identity matches pin; build still verifies asset bytes and signature.'))
        results.append(item('ostree-ci-drift', 'OSTree source release needs review', latest != TAG,
                            f'Pinned {TAG}, latest {latest}; no automatic version admission.'))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        unavailable = True
        results.append(item('ostree-ci-source', 'OSTree CI source identity check failed', True,
                            f'Pinned source or latest release check failed ({type(exc).__name__}); inspect run.'))
    try:
        changes = advisory_updates(fetch)
        results.append(item('ostree-ci-advisories', 'OSTree or Flatpak security review required', bool(changes),
                            'New/changed upstream advisories: ' + ', '.join(changes) if changes else
                            'No newer advisory metadata observed. GHSA-7cgc-gp99-6jmm remains unresolved upstream; guarded route requires continued qualification.'))
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as exc:
        unavailable = True
        results.append(item('ostree-ci-advisories', 'OSTree or Flatpak security review required', True,
                            f'Upstream advisory check failed ({type(exc).__name__}); no security clearance.'))
    try:
        floors_ok = version(flatpak) >= (1, 18, 6) and version(builder) >= (1, 4, 12)
        candidate = version(stable) >= (2026, 7)
        results.append(item('ostree-ci-fedora-floors', 'Fedora Flatpak tool security floors not met', not floors_ok,
                            f'Fedora Flatpak {flatpak}, Builder {builder}; minimum 1.18.6 and 1.4.12.'))
        results.append(item('ostree-ci-flatpak-behavior', 'Review changed Flatpak or Builder behavior',
                            flatpak != '1.18.6' or builder != '1.4.12',
                            f'Observed Flatpak {flatpak}, Builder {builder}; exact behavior must be requalified after changes.'))
        results.append(item('ostree-ci-retirement', 'Review retiring local OSTree construction', candidate,
                            f'Fedora signed stable OSTree {stable}; version observation only; require full security/ABI and both-architecture qualification before retirement.'))
    except (ValueError, TypeError):
        unavailable = True
        results.append(item('ostree-ci-fedora-floors', 'Fedora Flatpak tool version observation failed', True,
                            'Missing or malformed signed stable executable version; no clearance.'))
    return results, unavailable


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--ostree', required=True)
    parser.add_argument('--flatpak', required=True)
    parser.add_argument('--builder', required=True)
    parser.add_argument('--output', type=Path, required=True)
    args = parser.parse_args()
    results, unavailable = observe(args.ostree, args.flatpak, args.builder)
    args.output.write_text(json.dumps(results, indent=2) + '\n', encoding='utf-8')
    for result in results:
        print(result['key'], result['status'], result['detail'])
    return int(unavailable or any(r['status'] == 'fail' and r['key'] in ('ostree-ci-source', 'ostree-ci-advisories', 'ostree-ci-fedora-floors') for r in results))


if __name__ == '__main__':
    raise SystemExit(main())
