#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: CC0-1.0

# Local-only host qualification. No remotes, runtime installation or app build.
set -euo pipefail
[[ $# == 0 && $(id -u) == 0 ]]
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
validator=$(rpm -ql flatpak | grep '/flatpak-validate-icon$')
[[ -x $validator ]]
rpm -qf "$validator"
rpm -qf "$(command -v bwrap)"
linkage=$(ldd "$validator")
printf '%s\n' "$linkage"
if grep -F 'not found' <<< "$linkage"; then exit 1; fi
work=$(mktemp -d /var/tmp/broadcaster-local-sandbox-XXXXXXXX)
trap 'rm -rf -- "$work"' EXIT
png="$root/data/icons/hicolor/128x128/apps/io.github.Certain1989.Broadcaster.png"
svg="$root/data/icons/hicolor/symbolic/apps/io.github.Certain1989.Broadcaster-symbolic.svg"
timeout --kill-after=5s 45s "$validator" --sandbox 128 128 "$png" | grep -Fx 'format=png'
timeout --kill-after=5s 45s "$validator" --sandbox 128 128 "$svg" | grep -Fx 'format=svg'
printf 'not an image\n' > "$work/invalid.png"
set +e
timeout --kill-after=5s 45s "$validator" --sandbox 128 128 "$work/invalid.png" > "$work/result" 2>&1
result=$?
set -e
[[ $result == 1 ]]
cat "$work/result"
grep -F 'Format not recognized' "$work/result"
echo 'VALIDATOR_ORACLE: sandboxed PNG/SVG accepted and invalid marker rejected'
# Exercise actual bwrap network/PID namespace creation and an explicit filter.
# The validator itself uses namespaces, not this additional seccomp filter.
python3 - "$work/filter" <<'PY'
import ctypes as c
import errno
import os
import sys
lib = c.CDLL('libseccomp.so.2')
lib.seccomp_init.argtypes = [c.c_uint32]
lib.seccomp_init.restype = c.c_void_p
lib.seccomp_syscall_resolve_name.argtypes = [c.c_char_p]
lib.seccomp_rule_add.argtypes = [c.c_void_p, c.c_uint32, c.c_int, c.c_uint]
lib.seccomp_export_bpf.argtypes = [c.c_void_p, c.c_int]
lib.seccomp_release.argtypes = [c.c_void_p]
ctx = lib.seccomp_init(0x7fff0000)  # allow, except explicit harmless negative
if not ctx:
    raise SystemExit('seccomp init failed')
try:
    nr = lib.seccomp_syscall_resolve_name(b'getppid')
    if nr < 0 or lib.seccomp_rule_add(ctx, 0x00050000 | errno.EPERM, nr, 0):
        raise SystemExit('seccomp rule failed')
    with open(sys.argv[1], 'wb') as f:
        if lib.seccomp_export_bpf(ctx, f.fileno()):
            raise SystemExit('seccomp export failed')
finally:
    lib.seccomp_release(ctx)
PY
host_net=$(readlink /proc/self/ns/net)
host_pid=$(readlink /proc/self/ns/pid)
timeout --kill-after=5s 45s bwrap --unshare-ipc --unshare-net --unshare-pid --die-with-parent \
  --ro-bind / / --proc /proc --dev /dev --seccomp 3 -- \
  /usr/bin/python3 - "$host_net" "$host_pid" 3<"$work/filter" <<'PY'
import ctypes
import errno
import os
import sys
assert os.readlink('/proc/self/ns/net') != sys.argv[1]
assert os.readlink('/proc/self/ns/pid') != sys.argv[2]
lib = ctypes.CDLL(None, use_errno=True)
seccomp = ctypes.CDLL('libseccomp.so.2')
seccomp.seccomp_syscall_resolve_name.argtypes = [ctypes.c_char_p]
nr = seccomp.seccomp_syscall_resolve_name(b'getppid')
assert nr >= 0
# getppid's libc wrapper assumes success and need not set errno. Use the
# generic syscall wrapper to observe the kernel's actual denied result.
lib.syscall.restype = ctypes.c_long
ctypes.set_errno(0)
result = lib.syscall(ctypes.c_long(nr))
assert result == -1 and ctypes.get_errno() == errno.EPERM, (result, ctypes.get_errno())
assert any(s.startswith('Seccomp:') and s.split()[-1] == '2' for s in open('/proc/self/status'))
print('SANDBOX_ORACLE: distinct network/PID namespaces and enforced seccomp negative')
PY
