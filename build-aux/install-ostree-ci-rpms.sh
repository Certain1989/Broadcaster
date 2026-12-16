#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Input must be the immutable, digest-checked artifact of the successful
# native producer in this exact workflow run/attempt, never a cache or URL.
set -euo pipefail
export LC_ALL=C
[[ $# == 2 && ( $1 == verify || $1 == install ) && -d $2 ]]
mode=$1
source /etc/os-release
[[ $ID == fedora && $VERSION_ID == 45 && $(id -u) == 0 ]]
arch=$(uname -m)
[[ $arch == x86_64 || $arch == aarch64 ]]
[[ ${GITHUB_SHA:?} =~ ^[0-9a-f]{40}$ && ${GITHUB_RUN_ID:?} =~ ^[0-9]+$ && ${GITHUB_RUN_ATTEMPT:?} =~ ^[0-9]+$ ]]
cd "$2"
for f in SHA256SUMS PROVENANCE; do [[ -f $f && ! -L $f ]]; done
printf '%s\n' "source=$GITHUB_SHA" "run=$GITHUB_RUN_ID" "attempt=$GITHUB_RUN_ATTEMPT" "arch=$arch" \
  'upstream=43e0295e869927edfd41e7cb9cdf5ca8f8515a6f1460af4b381f1f701168494c' \
  'recipe=4eb34e702cbd28c59fd6a21ea2158d3fd35a722bc12bf467bcab98df01a89785' \
  'patch=b719b0673858be8f94e8e34de19f53fc6ef44240905be3c23e87b92333ef8aae' | cmp - PROVENANCE
# Verify only the exact expected package names; never interpret arbitrary
# paths or shell syntax from the supplied manifest. C locale fixes ordering.
names=(ostree-debuginfo ostree-debugsource ostree-devel ostree-grub2 ostree-libs-debuginfo ostree-libs ostree-tests-debuginfo ostree-tests ostree)
files=()
for name in "${names[@]}"; do files+=("$name-2026.7-0.2.ci.fc45.$arch.rpm"); done
mapfile -t files < <(printf '%s\n' "${files[@]}" | sort)
shopt -s nullglob
actual=(*.rpm)
[[ ${#actual[@]} == ${#files[@]} ]]
for i in "${!files[@]}"; do
  [[ ${actual[i]} == "${files[i]}" && -f ${files[i]} && ! -L ${files[i]} ]]
done
sha256sum -- "${files[@]}" | cmp - SHA256SUMS
for name in "${names[@]}"; do
  f="$name-2026.7-0.2.ci.fc45.$arch.rpm"
  [[ $(rpm -qp --qf '%{NAME} %{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}' "$f") == "$name 0:2026.7-0.2.ci.fc45.$arch" ]]
done
[[ $mode == install ]] || exit 0
# Resolve and replace the entire currently installed OSTree package family.
mapfile -t installed < <(rpm -qa --qf '%{NAME}\n' | grep -E '^ostree($|-)' | sort)
local_rpms=()
for name in "${installed[@]}"; do
  case "$name" in ostree|ostree-libs|ostree-tests|ostree-devel|ostree-grub2) ;; *) echo "Unexpected installed OSTree package: $name" >&2; exit 1;; esac
  local_rpms+=("./$name-2026.7-0.2.ci.fc45.$arch.rpm")
done
printf '%s\n' "${installed[@]}" | grep -Fx ostree
printf '%s\n' "${installed[@]}" | grep -Fx ostree-libs
# Local trust is limited to this verified package set and this transaction.
# No repositories participate; official package signature settings are intact.
timeout --kill-after=10s 120s dnf5 --no-plugins --disable-repo='*' --setopt=localpkg_gpgcheck=0 --best -y install "${local_rpms[@]}"
for name in "${installed[@]}"; do
  [[ $(rpm -q --qf '%{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}' "$name") == "0:2026.7-0.2.ci.fc45.$arch" ]]
done
rpm -qa --qf '%{NAME} %{VERSION}-%{RELEASE}.%{ARCH}\n' | grep -E '^ostree($|[- ])' | sort
lib=$(rpm -ql ostree-libs | grep -E '/libostree-1\.so\.1$')
rpm -qf "$(readlink -f "$lib")"
for executable in flatpak flatpak-builder ostree; do
  [[ $(command -v "$executable") == "/usr/bin/$executable" ]]
  rpm -qf "/usr/bin/$executable"
  linkage=$(ldd "/usr/bin/$executable")
  printf '%s\n' "$linkage"
  if grep -F 'not found' <<< "$linkage"; then exit 1; fi
  if [[ $executable == flatpak || $executable == ostree ]]; then
    linked=$(awk '/libostree-1.so.1 =>/ {print $3}' <<< "$linkage")
    [[ -n $linked && $(readlink -f "$linked") == "$(readlink -f "$lib")" ]]
  fi
  "$executable" --version
done
# Exact reviewed effective versions: newer Flatpak/Builder behavior needs review.
[[ $(flatpak --version) == 'Flatpak 1.18.6' ]]
[[ $(flatpak-builder --version | sed 's/^flatpak-builder[- ]//') == 1.4.12 ]]
[[ $(ostree --version | awk '/Version:/ {gsub(/[^0-9.]/,"",$2); print $2; exit}') == 2026.7 ]]
# Verify the actual GI library uses the admitted OSTree and matches the CLI RPM.
[[ $(rpm -q --qf '%{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}' flatpak-libs) == $(rpm -q --qf '%{EPOCHNUM}:%{VERSION}-%{RELEASE}.%{ARCH}' flatpak) ]]
typelib=$(rpm -ql flatpak-libs | grep -E '/Flatpak-1\.0\.typelib$')
rpm -qf "$typelib"
flatlib=$(rpm -ql flatpak-libs | grep -E '/libflatpak\.so\.0$')
rpm -qf "$(readlink -f "$flatlib")"
linkage=$(ldd "$flatlib")
printf '%s\n' "$linkage"
if grep -F 'not found' <<< "$linkage"; then exit 1; fi
linked=$(awk '/libostree-1.so.1 =>/ {print $3}' <<< "$linkage")
[[ -n $linked && $(readlink -f "$linked") == "$(readlink -f "$lib")" ]]
python3 -c 'import gi; gi.require_version("Flatpak", "1.0"); from gi.repository import Flatpak; print(Flatpak.Transaction.__gtype__)'
