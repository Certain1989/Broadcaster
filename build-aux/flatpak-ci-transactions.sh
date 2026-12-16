#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Shared host CI transactions. Use the base libflatpak API, not the CLI
# subclasses which may start a second transaction for an authenticator.
flatpak_ci_helper=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/flatpak-ci-transaction.py
flatpak_ci_check_refs() {
  local arch ref
  arch=$(uname -m)
  [[ $arch == x86_64 || $arch == aarch64 ]] || return 2
  (( $# > 0 )) || { echo 'Explicit runtime refs required' >&2; return 2; }
  for ref in "$@"; do
    [[ $ref =~ ^runtime/[A-Za-z0-9._-]+/$arch/[A-Za-z0-9._-]+$ ]] || {
      echo 'Invalid or non-native runtime ref' >&2; return 2;
    }
  done
}

flatpak_ci_configure_content() {
  [[ $# == 2 ]] || return 2
  python3 "$flatpak_ci_helper" configure-content "$1" "$2" || return
  export FLATPAK_CI_CONTENT_FALLBACK="$2"
}

flatpak_ci_run() {
  if [[ -n ${FLATPAK_CI_CONTENT_FALLBACK:-} ]]; then
    # The disposable system installation remains UID 0, but its network
    # transaction gets no capabilities, credentials or new privileges.
    timeout --kill-after=10s 600s /usr/bin/env -i HOME="$FLATPAK_SYSTEM_DIR/ci-home" PATH=/usr/bin:/bin LANG=C.UTF-8 \
      FLATPAK_SYSTEM_DIR="$FLATPAK_SYSTEM_DIR" FLATPAK_CI_REMOTE_URL="$FLATPAK_CI_REMOTE_URL" \
      FLATPAK_CI_KEYRING_SHA256="$FLATPAK_CI_KEYRING_SHA256" FLATPAK_CI_CONTENT_FALLBACK="$FLATPAK_CI_CONTENT_FALLBACK" \
      /usr/bin/setpriv --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all \
      /usr/bin/prlimit --as=6442450944:6442450944 --fsize=2147483648:2147483648 --cpu=600:600 -- \
      /usr/bin/python3 "$flatpak_ci_helper" "$@"
  else
    timeout --kill-after=10s 600s python3 "$flatpak_ci_helper" "$@"
  fi
}

flatpak_ci_install() {
  local remote=${1:-}
  [[ $remote =~ ^[A-Za-z][A-Za-z0-9_-]*$ ]] || return 2
  shift
  flatpak_ci_check_refs "$@" || return
  flatpak_ci_run install "$remote" "$@"
}

flatpak_ci_update() {
  flatpak_ci_check_refs "$@" || return
  flatpak_ci_run update "${FLATPAK_CI_REMOTE:?}" "$@"
}
