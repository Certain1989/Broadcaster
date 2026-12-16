#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Shared host CI transactions. Only explicit full runtime refs are accepted:
# a ref-less update invokes a separate AppStream pull that ignores this option.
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

flatpak_ci_install() {
  local remote=${1:-}
  [[ $remote =~ ^[A-Za-z][A-Za-z0-9_-]*$ ]] || return 2
  shift
  flatpak_ci_check_refs "$@" || return
  timeout --kill-after=10s 600s flatpak install --system --noninteractive -y --no-static-deltas "$remote" "$@"
}

flatpak_ci_update() {
  flatpak_ci_check_refs "$@" || return
  timeout --kill-after=10s 600s flatpak update --system --noninteractive -y --no-static-deltas "$@"
}
