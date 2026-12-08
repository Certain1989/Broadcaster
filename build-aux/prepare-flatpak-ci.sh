#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Shared Flatpak CI/release preparation, executed in the pinned openSUSE
# Tumbleweed container after signed OS updates and source checkout.
set -euo pipefail
case "${1:-}" in
  devel|production) profile="$1" ;;
  *) echo "Usage: $0 devel|production" >&2; exit 2 ;;
esac
test -n "${GITHUB_WORKSPACE:?}"
test -n "${GITHUB_ENV:?}"
cd "$GITHUB_WORKSPACE"
git config --global --add safe.directory "$GITHUB_WORKSPACE"

# Fail before compiling if tool versions or executable prerequisites regress.
zypper --non-interactive install --no-recommends flatpak flatpak-builder libostree libostree-1-1 xorg-x11-server-Xvfb xvfb-run xorg-x11-xauth ccache git python3 dbus-1 dbus-1-daemon glycin-loaders ca-certificates tar gzip
rpm -q flatpak flatpak-builder libostree libostree-1-1 bubblewrap glycin-loaders libglycin-2-0 libgdk_pixbuf-2_0-0
rpm -qf "$(command -v ostree)"
flatpak --version
flatpak-builder --version
ostree --version
for command in flatpak flatpak-builder ostree xvfb-run Xvfb python3 dbus-daemon dbus-run-session; do command -v "$command"; done
dbus-run-session -- true
at_least() {
  test "$(printf '%s\n' "$1" "$2" | sort -V | head -n1)" = "$1"
}
at_least 1.18.6 "$(flatpak --version | awk '{print $NF}')"
at_least 1.4.12 "$(flatpak-builder --version | sed 's/^flatpak-builder[- ]//')"
at_least 2026.7 "$(ostree --version | awk '/Version:/ {gsub(/[^0-9.]/,"",$2); print $2; exit}')"
df -h .

# Exercise the real sandboxed export validator with positive and negative inputs.
validator=$(rpm -ql flatpak | grep '/flatpak-validate-icon$')
test -x "$validator"
rpm -qf "$validator"
png="$GITHUB_WORKSPACE/data/icons/hicolor/128x128/apps/io.github.Certain1989.Broadcaster.png"
svg="$GITHUB_WORKSPACE/data/icons/hicolor/symbolic/apps/io.github.Certain1989.Broadcaster-symbolic.svg"
"$validator" --sandbox 128 128 "$png" | grep -Fx 'format=png'
"$validator" --sandbox 128 128 "$svg" | grep -Fx 'format=svg'
icon_work=$(mktemp -d /tmp/broadcaster-icon-check-XXXXXXXX)
trap 'rm -rf -- "$icon_work"' EXIT
printf 'not an image\n' > "$icon_work/invalid.png"
if "$validator" --sandbox 128 128 "$icon_work/invalid.png" > "$icon_work/result" 2>&1; then
  echo 'Invalid icon was accepted' >&2
  exit 1
fi
cat "$icon_work/result"
grep -F 'Format not recognized' "$icon_work/result"

# Fixture generators are host-only test tools, not application dependencies.
if [[ "$profile" == devel ]]; then
  zypper --non-interactive install --no-recommends ffmpeg-8 openssl-3
  command -v ffmpeg
  command -v openssl
  ffmpeg -version
  openssl version
  PYTHONPATH=tests/player python3 - <<'PY'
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

# Avoid cross-device updates of preinstalled SDKs and inherited builder caches.
work=$(mktemp -d /tmp/broadcaster-flatpak-XXXXXXXX)
export FLATPAK_SYSTEM_DIR="$work/installation"
mkdir -p "$FLATPAK_SYSTEM_DIR"
printf 'FLATPAK_SYSTEM_DIR=%s\n' "$FLATPAK_SYSTEM_DIR" >> "$GITHUB_ENV"
flatpak remote-add --system --if-not-exists flathub https://flathub.org/repo/flathub.flatpakrepo
flatpak install --system --noninteractive -y flathub org.gnome.Sdk//51 org.gnome.Platform//51
flatpak update --system --noninteractive -y org.gnome.Sdk//51 org.gnome.Platform//51
flatpak --system list --columns=ref,active,installation
