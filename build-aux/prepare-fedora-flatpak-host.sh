#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Prepare official fixed-release dependencies before the exact local RPM install.
# No SDK pulls or app builds here. No privilege/capability changes.
set -euo pipefail
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 && $(id -u) == 0 ]]
[[ $# == 1 && ( $1 == devel || $1 == production ) ]]
profile=$1
args=(--no-plugins --releasever=45 --repo=fedora,updates --best)
for repo in fedora updates; do
  args+=("--setopt=$repo.skip_if_unavailable=0" "--setopt=$repo.pkg_gpgcheck=1"
         "--setopt=$repo.sslverify=1" "--setopt=$repo.timeout=30")
done
packages=(flatpak flatpak-libs flatpak-builder ostree ostree-libs bubblewrap glycin-loaders glycin-libs gdk-pixbuf2
          python3-gobject-base dbus-daemon dbus-tools xorg-x11-server-Xvfb xorg-x11-xauth python3 ccache
          git ca-certificates tar gzip binutils which findutils diffutils curl gnupg2)
if [[ $profile == devel ]]; then packages+=(ffmpeg-free openssl); fi
timeout --kill-after=10s 600s dnf5 "${args[@]}" -y upgrade --refresh
timeout --kill-after=10s 600s dnf5 "${args[@]}" -y install "${packages[@]}"
rpm -q "${packages[@]}"
for command in flatpak flatpak-builder ostree bwrap xvfb-run Xvfb python3 dbus-daemon dbus-run-session; do
  command -v "$command"
done
dbus-run-session -- true
xvfb-run -a true
if [[ $profile == devel ]]; then
  ffmpeg -version
  openssl version
  PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=tests/player python3 - <<'PY'
from pathlib import Path
from tempfile import TemporaryDirectory
from mpv_http_probe import make_segment, hls_fixture_present
from mpv_tls_probe import make_certificate
with TemporaryDirectory(prefix="broadcaster-fixtures-") as directory:
    folder = Path(directory)
    hls_fixture_present(make_segment(folder), True)
    make_certificate(folder)
print("Required HLS and TLS fixture generation passed")
PY
fi
