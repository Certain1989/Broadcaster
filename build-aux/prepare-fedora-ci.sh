#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Execute only in an official, digest-pinned Fedora CI container.
set -euo pipefail
case "${1:-}" in
  native|native-audit|audit|packaging-preflight) profile=$1 ;;
  *) echo "Usage: $0 native|native-audit|audit|packaging-preflight" >&2; exit 2 ;;
esac
source /etc/os-release
[[ "$ID" == fedora && "$VERSION_ID" == 45 ]]
cat /etc/os-release
rpm -q fedora-repos fedora-gpg-keys
uname -m
# Limit repository selection to Fedora 45 release and stable updates. Do not
# override the distribution's metadata trust policy. RPM signatures and HTTPS
# validation are mandatory. DNF's mirror retries are bounded by the command.
dnf_args=(--no-plugins --releasever=45 --repo=fedora,updates --best)
for repo in fedora updates; do
  dnf_args+=("--setopt=$repo.skip_if_unavailable=0" "--setopt=$repo.pkg_gpgcheck=1"
    "--setopt=$repo.sslverify=1" "--setopt=$repo.timeout=30")
done
run_dnf() { timeout --kill-after=10s 600s dnf5 "${dnf_args[@]}" "$@"; }
run_dnf --refresh makecache
run_dnf repo info
# Patch the base filesystem within the fixed release, not to another release.
run_dnf -y upgrade
case "$profile" in
  native|native-audit)
    run_dnf -y install git ca-certificates tar gzip rust cargo rustfmt clippy \
      gcc gcc-c++ make pkgconf-pkg-config openssl-devel gtk4-devel libadwaita-devel \
      glib2-devel meson ninja-build blueprint-compiler gettext appstream desktop-file-utils \
      dbus-daemon dbus-tools lua xorg-x11-server-Xvfb xorg-x11-xauth python3 \
      libXtst-devel glibc-langpack-de glibc-langpack-fr time procps-ng \
      adwaita-icon-theme hicolor-icon-theme google-noto-sans-fonts
    for command in git cargo rustc gcc meson ninja blueprint-compiler gettext \
      glib-compile-resources glib-compile-schemas appstreamcli desktop-file-validate \
      dbus-daemon dbus-run-session lua Xvfb xvfb-run xauth python3 pkg-config; do
      command -v "$command"
    done
    rustc -vV
    cargo --version
    cargo fmt --version
    cargo clippy --version
    meson --version
    blueprint-compiler --version
    pkg-config --atleast-version=4.14 gtk4
    pkg-config --atleast-version=1.8 libadwaita-1
    pkg-config --exists xtst
    pkg-config --modversion gtk4 libadwaita-1 glib-2.0 xtst
    for language in de_DE.UTF-8 fr_FR.UTF-8; do
      [[ "$(LC_ALL="$language" locale charmap)" == UTF-8 ]]
      locale -a | grep -Fxi "${language/UTF-8/utf8}"
    done
    dbus-run-session -- true
    xvfb-run -a true
    ;;
  audit)
    run_dnf -y install git ca-certificates tar gzip rust cargo gcc gcc-c++ make \
      pkgconf-pkg-config openssl-devel
    ;;
  packaging-preflight)
    # Stop before installing SDKs or building bundles if the signed stable
    # packages cannot satisfy the existing executable version floors.
    run_dnf -y install flatpak flatpak-builder ostree ostree-libs bubblewrap
    rpm -q flatpak flatpak-builder ostree ostree-libs bubblewrap
    flatpak --version
    flatpak-builder --version
    ostree --version
    at_least() {
      [[ -n "$2" && "$(printf '%s\n' "$1" "$2" | sort -V | head -n1)" == "$1" ]]
    }
    at_least 1.18.6 "$(flatpak --version | awk '{print $NF}')"
    at_least 1.4.12 "$(flatpak-builder --version | sed 's/^flatpak-builder[- ]//')"
    at_least 2026.7 "$(ostree --version | awk '/Version:/ {gsub(/[^0-9.]/,"",$2); print $2; exit}')"
    ;;
esac
if [[ "$profile" == audit || "$profile" == native-audit ]]; then
  # Pin the upstream RustSec scanner; use its published locked dependencies.
  timeout --kill-after=10s 600s cargo install --locked --root /usr/local --version '=0.23.0' cargo-audit
  cargo audit --version
fi
# Include the actual package closure (with epoch and architecture) in the
# evidence and cache identity, not just the container's initial digest.
inventory=$(rpm -qa --qf '%{NAME}-%{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}\n' | LC_ALL=C sort)
printf '%s\n' "$inventory"
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
  printf 'abi=%s\n' "$(printf '%s\n' "$inventory" | sha256sum | cut -d' ' -f1)" >> "$GITHUB_OUTPUT"
fi
