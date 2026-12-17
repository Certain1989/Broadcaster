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

flatpak_ci_register_remote() {
  [[ $# == 2 ]] || return 2
  timeout --kill-after=5s 45s python3 "$flatpak_ci_helper" register-remote "$1" "$2"
}

flatpak_ci_configure_content() {
  [[ $# == 2 ]] || return 2
  python3 "$flatpak_ci_helper" configure-content "$1" "$2" || return
  export FLATPAK_CI_CONTENT_FALLBACK="$2"
}

flatpak_ci_verify_primary() {
  [[ $# == 1 ]] || return 2
  timeout --kill-after=5s 45s python3 "$flatpak_ci_helper" verify-primary "$1"
}

flatpak_ci_run() {
  [[ ! -v FLATPAK_CI_RETRY_OBJECT ]] || { echo 'Inherited retry object selector' >&2; return 78; }
  if [[ -n ${FLATPAK_CI_CONTENT_FALLBACK:-} ]]; then
    # Keep network connectivity but construct a new filesystem and PID view.
    # No bind of /, the checkout, runner home, /run or host device directories.
    (
      set -euo pipefail
      root=$(realpath -e -- "$FLATPAK_SYSTEM_DIR")
      [[ $root == "$FLATPAK_SYSTEM_DIR" && -d $root && $root != / ]]
      for name in ci-home ci-tmp ci-runtime; do
        [[ -d $root/$name && ! -L $root/$name ]]
      done
      fixture_args=()
      if [[ $FLATPAK_CI_REMOTE_URL =~ ^https://127\.0\.0\.1:[1-9][0-9]{0,4}/primary/$ ]]; then
        [[ -f $root/ci-fixture-ca.pem && ! -L $root/ci-fixture-ca.pem ]]
        fixture_args=(FLATPAK_CI_FIXTURE_CA=/installation/ci-fixture-ca.pem)
      fi
      canary=$(mktemp "$(dirname "$root")/ci-outside-XXXXXXXX")
      trap 'rm -f -- "$canary"' EXIT
      printf 'outside installation\n' > "$canary"
      # Only the current native Rust SDK extension's standalone real install
      # gets extra network wall time. All other transactions (including signed
      # fixtures and the final update) retain 600s; the CPU limit stays 600s.
      local wall=600 arch
      arch=$(uname -m)
      if [[ $# == 3 && $1 == install && $2 == flathub &&
            ( $arch == x86_64 || $arch == aarch64 ) &&
            $3 == "runtime/org.freedesktop.Sdk.Extension.rust-stable/$arch/26.08" &&
            $FLATPAK_CI_REMOTE_URL == https://dl.flathub.org/repo/ &&
            $FLATPAK_CI_CONTENT_FALLBACK == https://mirrors.ustc.edu.cn/flathub/ &&
            ! -v FLATPAK_CI_FIXTURE_CA ]]; then
        wall=900
      fi
      printf 'CONTENT_WALL_BUDGET: %ss\n' "$wall"
      # The trusted setpriv launcher alone retains SETPCAP to clear the
      # bounding set before exec. The acquisition process has no capabilities.
      timeout --kill-after=10s "${wall}s" /usr/bin/env -i PATH=/usr/bin:/bin LANG=C.UTF-8 \
        HOME=/installation/ci-home TMPDIR=/tmp XDG_RUNTIME_DIR=/installation/ci-runtime \
        FLATPAK_SYSTEM_DIR=/installation FLATPAK_CI_REMOTE_URL="$FLATPAK_CI_REMOTE_URL" \
        FLATPAK_CI_KEYRING_SHA256="$FLATPAK_CI_KEYRING_SHA256" FLATPAK_CI_CONTENT_FALLBACK="$FLATPAK_CI_CONTENT_FALLBACK" \
        FLATPAK_CI_HOST_MNT_NS="$(readlink /proc/self/ns/mnt)" FLATPAK_CI_HOST_PID_NS="$(readlink /proc/self/ns/pid)" \
        FLATPAK_CI_HOST_IPC_NS="$(readlink /proc/self/ns/ipc)" FLATPAK_CI_OUTSIDE_CANARY="$canary" \
        FLATPAK_CI_HOST_WORKSPACE="${GITHUB_WORKSPACE:-}" FLATPAK_CI_HOST_TEMP="${RUNNER_TEMP:-}" \
        "${fixture_args[@]}" /usr/bin/bwrap --unshare-pid --unshare-ipc --unshare-uts --die-with-parent --new-session --cap-drop ALL --cap-add CAP_SETPCAP \
        --ro-bind /usr /usr --symlink usr/bin /bin --symlink usr/sbin /sbin \
        --symlink usr/lib /lib --symlink usr/lib64 /lib64 \
        --ro-bind /etc/passwd /etc/passwd --ro-bind /etc/group /etc/group \
        --ro-bind /etc/nsswitch.conf /etc/nsswitch.conf --ro-bind /etc/hosts /etc/hosts \
        --ro-bind /etc/resolv.conf /etc/resolv.conf --ro-bind /etc/ld.so.cache /etc/ld.so.cache \
        --ro-bind /etc/pki/ca-trust /etc/pki/ca-trust --ro-bind /etc/pki/tls/certs /etc/pki/tls/certs \
        --ro-bind-try /etc/pki/tls/openssl.cnf /etc/pki/tls/openssl.cnf \
        --ro-bind-try /etc/crypto-policies /etc/crypto-policies --ro-bind-try /etc/ssl/certs /etc/ssl/certs \
        --ro-bind "$flatpak_ci_helper" /transaction.py --bind "$root" /installation \
        --bind "$root/ci-tmp" /tmp --dir /var --symlink /tmp /var/tmp --dir /run \
        --proc /proc --remount-ro /proc --dev /dev --chdir /installation --remount-ro / -- \
        /usr/bin/setpriv --bounding-set=-all --inh-caps=-all --ambient-caps=-all --no-new-privs \
        /usr/bin/prlimit --as=6442450944:6442450944 --fsize=2147483648:2147483648 --cpu=600:600 -- \
        /usr/bin/python3 /transaction.py "$@" </dev/null
    )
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
