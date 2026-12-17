#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Direct equivalent of the previous pinned Builder action, except that no
# automatic dependency installation or remote update is allowed here.
set -euo pipefail
[[ $# == 3 && -d ${FLATPAK_SYSTEM_DIR:?} ]]
manifest=$1
bundle=$2
arch=$3
[[ $arch == "$(uname -m)" && ( $arch == x86_64 || $arch == aarch64 ) ]]
[[ ${GITHUB_SHA:?} =~ ^[0-9a-f]{40}$ ]]
[[ $bundle =~ ^broadcaster[-.a-zA-Z0-9_]*\.flatpak$ ]]
case "$manifest" in
  build-aux/io.github.Certain1989.Broadcaster.Devel.json) app=io.github.Certain1989.Broadcaster.Devel ;;
  build-aux/io.github.Certain1989.Broadcaster.json) app=io.github.Certain1989.Broadcaster ;;
  *) echo 'Unreviewed Flatpak manifest' >&2; exit 2 ;;
esac
for path in repo flatpak_app flatpak-builder-state "$bundle"; do
  [[ ! -e $path && ! -L $path ]] || { echo "Non-fresh build path: $path" >&2; exit 1; }
done
generated=$(mktemp --suffix=.json build-aux/flatpak-ci-generated-XXXXXXXX)
trap 'rm -f -- "$generated"' EXIT
# Build tests retain real X11 and D-Bus plus the original test network args.
# Generate beside the manifest so its relative source paths are unchanged.
dbus-run-session -- xvfb-run --auto-servernum bash -s -- "$manifest" "$generated" "$arch" "$app" <<'BUILD'
set -euo pipefail
manifest=$1 generated=$2 arch=$3 app=$4
python3 - "$manifest" "$generated" "$app" <<'PY'
import json, os, sys
with open(sys.argv[1]) as f:
    m = json.load(f)
if m.get('id') != sys.argv[3] or m.get('branch', 'master') != 'master':
    raise SystemExit('Unexpected bundle identity')
if m['modules'][-1].get('name') != 'broadcaster':
    raise SystemExit('Expected final application module')
opts = m.setdefault('build-options', {})
opts['env'] = dict(opts.get('env', {}), DISPLAY=os.environ['DISPLAY'], DBUS_SESSION_BUS_ADDRESS=os.environ['DBUS_SESSION_BUS_ADDRESS'])
opts['test-args'] = ['--socket=x11', '--share=network', *opts.get('test-args', [])]
m['modules'][-1]['run-tests'] = True
with open(sys.argv[2], 'w') as f:
    json.dump(m, f)
PY
flatpak-builder --repo=repo --disable-rofiles-fuse --subject="Built from $GITHUB_SHA" \
  --force-clean --default-branch=master --arch="$arch" --state-dir=flatpak-builder-state \
  --verbose flatpak_app "$generated"
BUILD
flatpak build-bundle repo "$bundle" --runtime-repo=https://flathub.org/repo/flathub.flatpakrepo \
  --arch="$arch" -vv --ostree-verbose "$app" master
test -s "$bundle"
