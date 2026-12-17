#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Host tooling only. The caller must have qualified the signed Fedora closure
# and OSTree RPMs before entering this fresh installation.
set -euo pipefail
[[ $(id -u) == 0 ]]
[[ $# == 1 && -f $1 ]]
# The production path must never inherit fixture trust or a caller-selected
# content transport. Only the exact reviewed URL is enabled below.
[[ ! -v FLATPAK_CI_FIXTURE_CA && ! -v FLATPAK_CI_CONTENT_FALLBACK && ! -v FLATPAK_CI_RETRY_OBJECT ]]
manifest=$1
source "$(dirname "${BASH_SOURCE[0]}")/flatpak-ci-transactions.sh"
# Changes to the dependency shape require deliberate review, not an implicit
# Builder installation. Both current manifests share this exact closure.
python3 - "$manifest" <<'PY'
import json, sys
with open(sys.argv[1]) as f:
    m = json.load(f)
expected = ('org.gnome.Platform', '51', 'org.gnome.Sdk', ['org.freedesktop.Sdk.Extension.rust-stable'])
if tuple(m.get(k) for k in ('runtime', 'runtime-version', 'sdk', 'sdk-extensions')) != expected:
    raise SystemExit('Unreviewed Flatpak dependency change')
if any(m.get(k) for k in ('base', 'base-version', 'base-extensions', 'platform-extensions', 'add-build-extensions')):
    raise SystemExit('Unreviewed additional Flatpak dependencies')
PY
arch=$(uname -m)
[[ $arch == x86_64 || $arch == aarch64 ]]
sdk="runtime/org.gnome.Sdk/$arch/51"
platform="runtime/org.gnome.Platform/$arch/51"
# Do not reuse a system installation, build cache, remote or inherited SDK.
work=$(mktemp -d /var/tmp/broadcaster-flatpak-XXXXXXXX)
export FLATPAK_SYSTEM_DIR="$work/installation"
mkdir -p "$FLATPAK_SYSTEM_DIR"
# Import only the reviewed official key, using the reviewed stable URL.
# Fetch metadata over HTTPS; do not apply arbitrary descriptor options.
policy="$(dirname "${BASH_SOURCE[0]}")/flatpak-ci-flathub.py"
descriptor_status=$(timeout --kill-after=5s 60s curl --fail --show-error --silent --noproxy '*' --proto '=https' --proto-redir '=https' \
  --connect-timeout 10 --max-time 45 --max-filesize 65536 --write-out '%{http_code}' \
  --output "$work/flathub.flatpakrepo" https://dl.flathub.org/repo/flathub.flatpakrepo)
[[ $descriptor_status == 200 ]] || { echo 'Unexpected Flathub descriptor status' >&2; exit 1; }
export FLATPAK_CI_REMOTE=flathub
FLATPAK_CI_REMOTE_URL=$(python3 "$policy" descriptor "$work/flathub.flatpakrepo" "$work/flathub.gpg")
export FLATPAK_CI_REMOTE_URL
flatpak_ci_register_remote flathub "$work/flathub.gpg"
FLATPAK_CI_KEYRING_SHA256=$(python3 "$policy" keyring "$FLATPAK_SYSTEM_DIR/repo/flathub.trustedkeys.gpg" "$work/flathub.gpg")
export FLATPAK_CI_KEYRING_SHA256
# Keep the verified official remote as sole authority. This only enables the
# bounded fresh-transaction retry for an exact primary ordinary-object 404.
flatpak_ci_configure_content flathub https://mirrors.ustc.edu.cn/flathub/
flatpak_ci_install flathub "$sdk" "$platform"
# The SDK advertises the Rust extension's version. Mirror Builder's lookup
# (specific group, then parent group, then runtime version), without invoking
# its automatic dependency installer. Never select beta/nightly remotes.
extension_branch_from_sdk() {
  flatpak info --system --show-metadata "$sdk" | python3 -c '
import configparser, re, sys
m = configparser.ConfigParser(interpolation=None, strict=True)
m.read_file(sys.stdin)
for group in ("Extension org.freedesktop.Sdk.Extension.rust-stable", "Extension org.freedesktop.Sdk.Extension"):
    if m.has_section(group):
        branch = m.get(group, "version", fallback="51")
        if not re.fullmatch(r"[A-Za-z0-9._-]+", branch) or any(t in branch.lower() for t in ("beta", "nightly")):
            raise SystemExit("Unreviewed extension branch")
        print(branch)
        break
else:
    raise SystemExit("SDK does not advertise the required Rust extension")
'
}
extension_branch=$(extension_branch_from_sdk)
extension="runtime/org.freedesktop.Sdk.Extension.rust-stable/$arch/$extension_branch"
flatpak_ci_install flathub "$extension"
flatpak_ci_update "$sdk" "$platform" "$extension"
[[ $(extension_branch_from_sdk) == "$extension_branch" ]] || { echo "SDK extension branch changed during update" >&2; exit 1; }
for ref in "$sdk" "$platform" "$extension"; do
  commit=$(flatpak info --system --show-commit "$ref")
  [[ $commit =~ ^[0-9a-f]{64}$ ]]
  printf '%s %s\n' "$ref" "$commit"
done
flatpak --system list --columns=ref,origin,active,installation
# The final guarded update has verified every requested ref online. Recheck
# the actual local remote and keyring before handing the installation to Builder.
flatpak_ci_verify_primary flathub
unset FLATPAK_CI_CONTENT_FALLBACK
printf 'FLATPAK_SYSTEM_DIR=%s\n' "$FLATPAK_SYSTEM_DIR" >> "${GITHUB_ENV:?}"
