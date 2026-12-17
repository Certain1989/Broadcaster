#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Diagnostic only: a tiny signed loopback repository, ordinary valid deltas,
# and a fresh root-owned system installation matching the CI install path.
# Do not exercise remote delta decompression with malformed inputs.
set -euo pipefail
source "$(dirname "${BASH_SOURCE[0]}")/../../build-aux/flatpak-ci-transactions.sh"
[[ $(id -u) == 0 ]]
arch=$(uname -m)
[[ $arch == x86_64 || $arch == aarch64 ]]
work=$(mktemp -d /var/tmp/broadcaster-delta-test-XXXXXXXX)
server_pid=''
cleanup() {
  if [[ -n $server_pid ]]; then kill "$server_pid" 2>/dev/null || true; wait "$server_pid" 2>/dev/null || true; fi
  GNUPGHOME="$work/keys" gpgconf --kill all 2>/dev/null || true
  rm -rf -- "$work"
}
trap cleanup EXIT
mkdir -m 700 "$work/keys"
export GNUPGHOME="$work/keys"
gpg --batch --passphrase '' --quick-generate-key 'Local delta fixture' rsa2048 sign 1d
key=$(gpg --batch --with-colons --list-secret-keys | awk -F: '$1=="fpr" {print $10; exit}')
[[ -n $key ]]
gpg --batch --export "$key" > "$work/public-key.gpg"
mkdir -p "$work/runtime/usr/share/fixture" "$work/runtime/files"
app=org.example.BroadcasterDeltaFixture
ref="runtime/$app/$arch/1"
ext="$app.Extension"
extref="runtime/$ext/$arch/1"
mkdir -p "$work/runtime/usr/extension" "$work/extension/usr/share/fixture" "$work/extension/files"
printf '[Runtime]\nname=%s\n\n[Extension %s]\ndirectory=extension\nversion=1\n' "$app" "$ext" > "$work/runtime/metadata"
printf '[Runtime]\nname=%s\n\n[ExtensionOf]\nref=%s\n' "$ext" "$ref" > "$work/extension/metadata"
# Normal, small deterministic fixture data. No compression-bomb payload.
python3 - "$work/runtime/usr/share/fixture" <<'PY'
import pathlib, random, sys
root = pathlib.Path(sys.argv[1])
for i in range(4):
    root.joinpath(f'data-{i}').write_bytes(random.Random(i).randbytes(256 * 1024))
PY
export_version() {
  printf '%s\n' "$1" > "$work/runtime/usr/share/fixture/version"
  flatpak build-export --runtime --arch="$arch" --no-update-summary "${@:2}" \
    --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$work/repo" "$work/runtime" 1
  printf 'related %s\n' "$1" > "$work/extension/usr/share/fixture/version"
  flatpak build-export --runtime --arch="$arch" --no-update-summary \
    --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$work/repo" "$work/extension" 1
  flatpak build-update-repo --no-update-appstream --generate-static-deltas --static-delta-jobs=2 \
    --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$work/repo"
  ostree --repo="$work/repo" rev-parse "$ref"
}
export_version 1
first=$(ostree --repo="$work/repo" rev-parse "$ref")
ostree --repo="$work/repo" static-delta list | grep -Fx "$first"
# The server records only request paths; no credentials or private keys leave
# this directory. In guarded mode it rejects any delta-part request.
python3 - "$work" <<'PY' > "$work/server-output" 2>&1 &
import http.server, pathlib, sys, urllib.parse
root = pathlib.Path(sys.argv[1])
class Handler(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(root / 'repo'), **kwargs)
    def do_GET(self):
        path = urllib.parse.urlsplit(self.path).path
        with (root / 'requests').open('a') as log:
            log.write(path + '\n')
        if (root / 'guard').exists() and path.startswith('/deltas/'):
            self.send_error(403, 'Delta request forbidden in guarded fixture')
            return
        super().do_GET()
    def log_message(self, fmt, *args):
        pass
with http.server.ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
    (root / 'port').write_text(str(server.server_address[1]))
    server.serve_forever()
PY
server_pid=$!
for _ in {1..100}; do [[ -s "$work/port" ]] && break; kill -0 "$server_pid"; sleep 0.1; done
[[ -s "$work/port" ]]
url="http://127.0.0.1:$(cat "$work/port")"
select_installation() {
  local fresh=0
  export FLATPAK_SYSTEM_DIR="$work/$1"
  mkdir -p "$FLATPAK_SYSTEM_DIR"
  [[ -f $FLATPAK_SYSTEM_DIR/repo/config ]] || fresh=1
  if [[ $1 == guarded ]]; then touch "$work/guard"; else rm -f "$work/guard"; fi
  : > "$work/requests"
  # The same system installation scope used for CI, with no inherited refs.
  flatpak remote-add --system --if-not-exists --gpg-import="$work/public-key.gpg" fixture "$url"
  ostree --repo="$FLATPAK_SYSTEM_DIR/repo" config get 'remote "fixture".gpg-verify' | grep -Fx true
  export FLATPAK_CI_REMOTE=fixture FLATPAK_CI_REMOTE_URL="$url"
  export FLATPAK_CI_KEYRING_SHA256=$(sha256sum "$FLATPAK_SYSTEM_DIR/repo/fixture.trustedkeys.gpg" | awk '{print $1}')
  if [[ $1 == guarded ]]; then
    if grep -q '^/deltas/' "$work/requests"; then exit 1; fi
    if [[ $fresh == 1 ]]; then
      grep -E '^/(summary|summaries/)' "$work/requests"
      echo 'REMOTE_ADD_ORACLE: no delta content request'
    fi
  fi
}
run_transaction() {
  local mode=$1 operation=$2 expected=$3
  local extcommit
  extcommit=$(ostree --repo="$work/repo" rev-parse "$extref")
  local -a args=(--system --noninteractive -y)
  if [[ $mode == guarded ]]; then touch "$work/guard"; else rm -f "$work/guard"; fi
  : > "$work/requests"
  case "$mode:$operation" in
    guarded:install) flatpak_ci_install fixture "$ref" ;;
    guarded:update) flatpak_ci_update "$ref" "$extref" ;;
    control:install) timeout --kill-after=5s 90s flatpak install "${args[@]}" fixture "$ref" ;;
    control:update) timeout --kill-after=5s 90s flatpak update "${args[@]}" "$ref" "$extref" ;;
    *) exit 2 ;;
  esac
  [[ $(flatpak info --system --show-commit "$ref") == "$expected" ]]
  [[ $(flatpak info --system --show-commit "$extref") == "$extcommit" ]]
  printf 'RELATED_ORACLE: %s %s exact related signed commit\n' "$mode" "$operation"
  if [[ $mode == guarded ]]; then
    if grep -q '^/deltas/' "$work/requests"; then cat "$work/requests"; echo 'Unexpected delta content request' >&2; exit 1; fi
    grep -q '^/objects/' "$work/requests"
  else
    grep -q '^/deltas/' "$work/requests"
  fi
  printf 'DELTA_ORACLE: %s %s exact signed commit, expected request behavior\n' "$mode" "$operation"
}
select_installation control
run_transaction control install "$first"
select_installation guarded
run_transaction guarded install "$first"
export_version 2
second=$(ostree --repo="$work/repo" rev-parse "$ref")
[[ $first != "$second" ]]
ostree --repo="$work/repo" static-delta list | grep -Fx "$first-$second"
select_installation control
run_transaction control update "$second"
select_installation guarded
run_transaction guarded update "$second"

# Advertise an ordinary, signed new runtime revision and an unexpected
# authenticator in the remote metadata. No authenticator program is supplied.
# The restricted API must reject the transaction before any delta fetch or
# deployment, even though the previous remote configuration was benign.
export_version 3 --token-type=1
third=$(ostree --repo="$work/repo" rev-parse "$ref")
[[ $second != "$third" ]]
flatpak build-update-repo --no-update-appstream --authenticator-name=org.example.UnexpectedAuthenticator \
  --authenticator-install --gpg-sign="$key" --gpg-homedir="$GNUPGHOME" "$work/repo"
: > "$work/requests"
set +e
flatpak_ci_update "$ref" "$extref" > "$work/auth-result" 2>&1
result=$?
set -e
cat "$work/auth-result"
[[ $result == 78 ]]
grep -E '^REMOTE_POLICY_REJECTED: (unexpected authenticator metadata|unexpected authentication request|install-authenticator|unreviewed remote operation)$' "$work/auth-result"
if grep -q '^/deltas/' "$work/requests"; then exit 1; fi
grep -E '^/(summary|summaries/)' "$work/requests"
[[ $(flatpak info --system --show-commit "$ref") == "$second" ]]
echo 'AUTHENTICATOR_ORACLE: signed metadata refresh rejected before delta fetch or deployment'
