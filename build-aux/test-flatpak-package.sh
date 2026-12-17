#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Validate the actual build, without installing a bundle or fetching a remote.
set -euo pipefail
[[ $# == 3 && -d ${FLATPAK_SYSTEM_DIR:?} ]]
app=$1 bundle=$2 arch=$3
[[ $arch == "$(uname -m)" && ( $arch == x86_64 || $arch == aarch64 ) ]]
[[ $app == io.github.Certain1989.Broadcaster || $app == io.github.Certain1989.Broadcaster.Devel ]]
[[ $bundle =~ ^broadcaster[-.a-zA-Z0-9_]*\.flatpak$ && -s $bundle && ! -L $bundle ]]
test -x flatpak_app/files/bin/mpv
test -x flatpak_app/files/bin/broadcaster
grep -Fx "name=$app" flatpak_app/metadata
work=$(mktemp -d /var/tmp/broadcaster-package-check-XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
wrapper="$work/mpv"
cat > "$wrapper" <<'WRAPPER'
#!/bin/sh
exec flatpak build --share=network flatpak_app mpv "$@"
WRAPPER
chmod +x "$wrapper"
PYTHONDONTWRITEBYTECODE=1 python3 -m unittest discover -s tests/player -p 'test_mpv_*.py'
PYTHONDONTWRITEBYTECODE=1 python3 tests/player/mpv_http_probe.py --mpv "$wrapper" --expect-version 0.42 --require-hls
PYTHONDONTWRITEBYTECODE=1 python3 tests/player/mpv_tls_probe.py --mpv "$wrapper" --expect-version 0.42
PYTHONDONTWRITEBYTECODE=1 python3 tests/player/mpv_luajit_probe.py --build-root flatpak_app --expect-version 0.42
# Self-generated, same-job bundle only; no remote install or pull.
ref="app/$app/$arch/master"
ostree --repo="$work/repo" init --mode=archive-z2
flatpak build-import-bundle "$work/repo" "$bundle"
ostree --repo="$work/repo" refs | grep -Fx "$ref"
exported=$(ostree --repo=repo rev-parse "$ref")
[[ $exported =~ ^[0-9a-f]{64}$ && $(ostree --repo="$work/repo" rev-parse "$ref") == "$exported" ]]
printf 'Verified local bundle %s %s\n' "$ref" "$exported"
sha256sum "$bundle"
flatpak --system list --columns=ref,active,installation
flatpak build flatpak_app mpv --version
flatpak build flatpak_app sh -c 'set -e; for p in gtk4 libadwaita-1 openssl libavformat libavcodec; do printf "%s: " "$p"; pkg-config --modversion "$p"; done'
