#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Shared CI/release gate. No later OS updates or remote dependency bootstrap.
set -euo pipefail
[[ $# == 1 && ( $1 == devel || $1 == production ) ]]
profile=$1
cd "${GITHUB_WORKSPACE:?}"
git config --global --add safe.directory "$GITHUB_WORKSPACE"
[[ $(git rev-parse HEAD) == "${GITHUB_SHA:?}" && $(uname -m) == "${ARCH:?}" ]]
[[ -d ${RPM_DIR:?} ]]
bash build-aux/prepare-fedora-flatpak-host.sh "$profile"
bash build-aux/install-ostree-ci-rpms.sh install "$RPM_DIR"
bash build-aux/qualify-flatpak-sandbox.sh
# Exercise the exact acquisition sandbox in the existing packaging container
# using only signed, small local fixtures. Real runtime preparation is a
# separate caller step after the admission gate.
timeout --kill-after=10s 240s bash .github/scripts/test-ostree-content-fallback.sh 2>&1 | tee "$GITHUB_WORKSPACE/content-oracle.log"
for oracle in primary unchanged-update unavailable-authority fallback missing wrong-content drift wrong-signature tls-primary-downgrade tls-primary-cross tls-content-downgrade tls-content-cross tls-untrusted-cert exact-object second-missing inherited-selector; do
  grep -Fx "CONTENT_ORACLE: $oracle" "$GITHUB_WORKSPACE/content-oracle.log"
done
df -h .
