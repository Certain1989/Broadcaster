#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

work_dir=$1
index=16145613663a5e031a1c63d18496399a5a3479833d306c039d8f8c337cae66e3
source_digest=eb2a0598934416223d4c91eb644e1348ce854f7469d93080bfb52e777216992f
repository=ghcr.io/certain1989/broadcaster-ci-fedora
umask 077
registry_auth=$(mktemp -d)
trap 'rm -rf -- "$registry_auth"' EXIT
authfile="$registry_auth/auth.json"
printf '%s\n' "$GHCR_PUBLISH_TOKEN" | skopeo login --authfile "$authfile" --username "$GITHUB_ACTOR" --password-stdin ghcr.io
unset GHCR_PUBLISH_TOKEN

policy="$work_dir/publication-policy.json"
python3 - "$work_dir" "$policy" <<'PY'
import json
import sys
from pathlib import Path
base, policy = map(Path, sys.argv[1:])
Path(policy).write_text(json.dumps({
    "default": [{"type": "reject"}],
    "transports": {
        "oci": {str(base / path): [{"type": "insecureAcceptAnything"}]
                for path in ("image", "source")},
    },
}))
PY

publish() {
  local layout=$1 tag=$2 digest=$3 existing
  # Treat authentication, transport, and other unknown failures as fatal.
  if skopeo inspect --authfile "$authfile" --raw "docker://$repository:$tag" > "$registry_auth/current" 2> "$registry_auth/error"; then
    existing=$(sha256sum "$registry_auth/current" | cut -d ' ' -f1)
    [[ "$existing" == "$digest" ]] || { echo "Existing tag differs: $tag" >&2; return 1; }
  else
    grep -Eiq 'manifest unknown|name unknown' "$registry_auth/error" || { cat "$registry_auth/error" >&2; return 1; }
    skopeo --policy "$policy" copy --dest-authfile "$authfile" --all --preserve-digests "$layout" "docker://$repository:$tag"
  fi
  skopeo inspect --authfile "$authfile" --raw "docker://$repository:$tag" > "$registry_auth/current"
  printf '%s  %s\n' "$digest" "$registry_auth/current" | sha256sum --check
  printf '%s@sha256:%s\n' "$repository" "$digest"
}

publish "oci:$work_dir/source:source" "sources-$index" "$source_digest"
publish "oci:$work_dir/image:verified" "index-$index" "$index"
