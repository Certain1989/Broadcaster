#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Only small, ordinary signed repositories on loopback. No external pulls.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/../../build-aux/flatpak-ci-transactions.sh"
[[ $(id -u) == 0 ]]
arch=$(uname -m)
work=$(mktemp -d /var/tmp/broadcaster-content-test-XXXXXXXX)
server_pid=''
cleanup() {
  if [[ -n $server_pid ]]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
  GNUPGHOME="$work/keys" gpgconf --kill all 2>/dev/null || true
  rm -rf -- "$work"
}
trap cleanup EXIT
mkdir -m 700 "$work/keys"
export GNUPGHOME="$work/keys"
gpg --batch --passphrase '' --quick-generate-key 'Local content fixture' rsa2048 sign 1d
key=$(gpg --batch --with-colons --list-secret-keys | awk -F: '$1=="fpr" {print $10; exit}')
gpg --batch --export "$key" > "$work/public-key.gpg"
gpg --batch --passphrase '' --quick-generate-key 'Different local content fixture' rsa2048 sign 1d
wrong_key=$(gpg --batch --with-colons --list-secret-keys 'Different local content fixture' | awk -F: '$1=="fpr" {print $10; exit}')
[[ -n $key && -n $wrong_key && $key != "$wrong_key" ]]
gpg --batch --export "$wrong_key" > "$work/wrong-key.gpg"
app=org.example.BroadcasterContentFixture
ref="runtime/$app/$arch/1"
mkdir -p "$work/runtime/usr/share/fixture" "$work/runtime/files"
printf '[Runtime]\nname=%s\n' "$app" > "$work/runtime/metadata"
printf 'ordinary original payload\n' > "$work/runtime/usr/share/fixture/payload"
printf 'ordinary different payload\n' > "$work/runtime/usr/share/fixture/other"
export_repo() {
  flatpak build-export --runtime --arch="$arch" --no-update-summary \
    --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$1" "$work/runtime" 1
  flatpak build-update-repo --no-update-appstream --generate-static-deltas --static-delta-jobs=2 \
    --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$1"
}
export_repo "$work/primary"
expected=$(ostree --repo="$work/primary" rev-parse "$ref")
object_path() {
  local oid
  oid=$(ostree --repo="$work/primary" ls -C "$ref" "/files/share/fixture/$1" | grep -oE '[a-f0-9]{64}')
  [[ $oid =~ ^[a-f0-9]{64}$ ]]
  printf 'objects/%s/%s.filez\n' "${oid:0:2}" "${oid:2}"
}
object=$(object_path payload)
other=$(object_path other)
[[ $object != "$other" && -s $work/primary/$object && -s $work/primary/$other ]]
cp -a "$work/primary" "$work/mirror"
# The secondary has a different correctly signed ref. It must not be able to
# select that revision or provide the authoritative summary/signatures.
printf 'alternate revision\n' > "$work/runtime/usr/share/fixture/payload"
export_repo "$work/mirror"
[[ $(ostree --repo="$work/mirror" rev-parse "$ref") != "$expected" ]]
cp "$work/primary/$object" "$work/original.filez"
python3 - "$work" "$object" <<'PY' > "$work/server-output" 2>&1 &
import http.server, pathlib, sys, urllib.parse
root = pathlib.Path(sys.argv[1])
missing_path = "/primary/" + sys.argv[2]
class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(root), **kwargs)
    def do_GET(self):
        path = urllib.parse.urlsplit(self.path).path
        with (root / 'requests').open('a') as log:
            log.write(path + '\n')
        if '/deltas/' in path or not path.startswith(('/primary/', '/mirror/')):
            self.send_error(403)
            return
        if path.startswith('/mirror/') and not path.startswith('/mirror/objects/'):
            self.send_error(403)
            return
        if path.startswith('/mirror/') and path.endswith('.commitmeta'):
            self.send_error(403)
            return
        if (root / 'deny-summary').exists() and path.startswith(('/primary/summary', '/primary/summaries/')):
            self.send_error(403)
            return
        # Serve a genuinely changed, signed primary snapshot only after the
        # first missing-object response in the drift test. Keep request logs
        # in the original authority namespace; the mirror cannot select refs.
        if 'If-Modified-Since' in self.headers:
            del self.headers['If-Modified-Since']
        if 'If-None-Match' in self.headers:
            del self.headers['If-None-Match']
        if path == missing_path and (root / 'switch-primary').exists() and not (root / 'switched').exists():
            self.send_error(404)
            (root / 'switched').touch()
            return
        if path.startswith('/primary/') and (root / 'switched').exists():
            self.path = '/mirror/' + path.removeprefix('/primary/')
        super().do_GET()
    def log_message(self, fmt, *args):
        pass
with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
    (root / 'port').write_text(str(server.server_address[1]))
    server.serve_forever()
PY
server_pid=$!
for _ in {1..100}; do [[ -s "$work/port" ]] && break; kill -0 "$server_pid"; sleep 0.1; done
[[ -s $work/port ]]
base="http://127.0.0.1:$(cat "$work/port")"
select_installation() {
  export FLATPAK_SYSTEM_DIR="$work/install-$1"
  unset FLATPAK_CI_CONTENT_FALLBACK
  mkdir -p "$FLATPAK_SYSTEM_DIR"
  : > "$work/requests"
  flatpak remote-add --system --gpg-import="$2" fixture "$base/primary/" || return
  export FLATPAK_CI_REMOTE=fixture FLATPAK_CI_REMOTE_URL="$base/primary/"
  export FLATPAK_CI_KEYRING_SHA256=$(sha256sum "$FLATPAK_SYSTEM_DIR/repo/fixture.trustedkeys.gpg" | awk '{print $1}')
  flatpak_ci_configure_content fixture "$base/mirror/" || return
}
check_requests() {
  grep -E '^/primary/(summary|summaries/)' "$work/requests"
  if grep -E '/deltas/|^/mirror/(summary|summaries/|refs/)|^/mirror/.*\.commitmeta$' "$work/requests"; then exit 1; fi
}
check_fallback() {
  python3 - "$work/requests" "$object" <<'PY'
import sys
from pathlib import Path
paths = Path(sys.argv[1]).read_text().splitlines()
assert paths.index('/primary/' + sys.argv[2]) < paths.index('/mirror/' + sys.argv[2])
PY
}
positive() {
  select_installation "$1" "$work/public-key.gpg"
  flatpak_ci_install fixture "$ref" 2>&1 | tee "$work/result"
  grep -Fx 'CONTENT_LIMIT_ORACLE: no capabilities, no new privileges, bounded address space/file/CPU' "$work/result"
  grep -Fx 'CONTENT_ISOLATION_ORACLE: private mount/PID/IPC namespaces, read-only inputs, isolated writable paths' "$work/result"
  grep -Fx 'CONTENT_AUTHORITY_ORACLE: all requested refs resolved online and match installed commits' "$work/result"
  [[ $(flatpak info --system --show-commit "$ref") == "$expected" ]]
  check_requests
  if [[ $1 == primary ]]; then
    if grep -q '^/mirror/' "$work/requests"; then exit 1; fi
  else
    check_fallback
    grep -Fx 'CONTENT_RETRY_ORACLE: typed primary ordinary-object HTTP 404; no deployment' "$work/result"
    grep -Fx 'CONTENT_PLAN_ORACLE: identical signed primary commit plan' "$work/result"
  fi
  if ostree --repo="$FLATPAK_SYSTEM_DIR/repo" config get 'remote "fixture".contenturl'; then exit 1; fi
  echo "CONTENT_ORACLE: $1"
}
negative() {
  select_installation "$1" "$work/public-key.gpg"
  set +e
  flatpak_ci_install fixture "$ref" > "$work/result" 2>&1
  result=$?
  set -e
  cat "$work/result"
  [[ $result == 78 ]]
  grep -Fx 'CONTENT_LIMIT_ORACLE: no capabilities, no new privileges, bounded address space/file/CPU' "$work/result"
  grep -Fx 'CONTENT_ISOLATION_ORACLE: private mount/PID/IPC namespaces, read-only inputs, isolated writable paths' "$work/result"
  grep -Ei "$2" "$work/result"
  if flatpak info --system --show-commit "$ref"; then exit 1; fi
  check_requests
  check_fallback
  grep -Fx 'CONTENT_RETRY_ORACLE: typed primary ordinary-object HTTP 404; no deployment' "$work/result"
  grep -Fx 'CONTENT_PLAN_ORACLE: identical signed primary commit plan' "$work/result"
  echo "CONTENT_ORACLE: $1"
}
positive primary
# An unchanged signed update is legitimate, but the installed ref cannot
# stand in for an unavailable authoritative summary/index.
: > "$work/requests"
flatpak_ci_update "$ref" 2>&1 | tee "$work/result"
grep -Fx 'CONTENT_AUTHORITY_ORACLE: all requested refs resolved online and match installed commits' "$work/result"
[[ $(flatpak info --system --show-commit "$ref") == "$expected" ]]
check_requests
if grep -q '^/mirror/' "$work/requests"; then exit 1; fi
echo 'CONTENT_ORACLE: unchanged-update'
: > "$work/requests"
touch "$work/deny-summary"
set +e
flatpak_ci_update "$ref" > "$work/result" 2>&1
result=$?
set -e
cat "$work/result"
[[ $result == 78 ]]
grep -F 'REMOTE_POLICY_REJECTED: authoritative remote resolution failed:' "$work/result"
[[ $(flatpak info --system --show-commit "$ref") == "$expected" ]]
check_requests
if grep -q '^/mirror/' "$work/requests"; then exit 1; fi
rm "$work/deny-summary"
echo 'CONTENT_ORACLE: unavailable-authority'
rm "$work/primary/$object"
positive fallback
rm "$work/mirror/$object"
negative missing 'HTTP 404'
# Serve a different, valid small object in place of the requested object.
cp "$work/mirror/$other" "$work/mirror/$object"
negative wrong-content 'checksum|corrupt'
cp "$work/original.filez" "$work/primary/$object"
cp "$work/original.filez" "$work/mirror/$object"
# An authentic but changed primary plan must stop before any alternate pull.
touch "$work/switch-primary"
select_installation drift "$work/public-key.gpg"
set +e
flatpak_ci_install fixture "$ref" > "$work/result" 2>&1
result=$?
set -e
cat "$work/result"
[[ $result == 78 && -f $work/switched ]]
grep -Fx 'CONTENT_RETRY_ORACLE: typed primary ordinary-object HTTP 404; no deployment' "$work/result"
grep -Fx 'REMOTE_POLICY_REJECTED: retry plan changed' "$work/result"
if flatpak info --system --show-commit "$ref" || grep -q '^/mirror/' "$work/requests"; then exit 1; fi
check_requests
rm "$work/switch-primary" "$work/switched"
echo 'CONTENT_ORACLE: drift'
# A distinct local signing key must not authorize the primary's signed refs.
set +e
(select_installation wrong-signature "$work/wrong-key.gpg" && flatpak_ci_install fixture "$ref") > "$work/result" 2>&1
result=$?
set -e
cat "$work/result"
[[ $result != 0 && $result != 124 ]]
grep -Ei 'signature|GPG|public key' "$work/result"
export FLATPAK_SYSTEM_DIR="$work/install-wrong-signature"
if flatpak info --system --show-commit "$ref"; then exit 1; fi
check_requests
echo 'CONTENT_ORACLE: wrong-signature'
