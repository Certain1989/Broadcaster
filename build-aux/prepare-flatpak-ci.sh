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
case "$profile" in
  devel) manifest=build-aux/io.github.Certain1989.Broadcaster.Devel.json ;;
  production) manifest=build-aux/io.github.Certain1989.Broadcaster.json ;;
esac
bash build-aux/prepare-fedora-flatpak-host.sh "$profile"
bash build-aux/install-ostree-ci-rpms.sh install "$RPM_DIR"
bash build-aux/qualify-flatpak-sandbox.sh
# Only after all local checks succeed, create a fresh, guarded installation.
bash build-aux/prepare-flatpak-runtime-ci.sh "$manifest"
df -h .
