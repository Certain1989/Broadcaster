#!/usr/bin/env bash
# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
set -euo pipefail

work_dir=$1
index=16145613663a5e031a1c63d18496399a5a3479833d306c039d8f8c337cae66e3
mkdir -p "$work_dir"
# The upstream image has no verified OCI signature. Require its reviewed
# immutable digest and verify every OCI object. Keep HTTPS verification enabled.
printf '%s\n' '{"default":[{"type":"reject"}],"transports":{"docker":{"quay.io/fedora/fedora":[{"type":"insecureAcceptAnything"}]}}}' > "$work_dir/acquisition-policy.json"
skopeo --policy "$work_dir/acquisition-policy.json" copy --all --preserve-digests \
  "docker://quay.io/fedora/fedora@sha256:$index" "oci:$work_dir/image:verified"
python3 tools/maintenance/fedora_image_retention.py verify-layout --role current --layout "$work_dir/image"
python3 tools/maintenance/fedora-publisher/build_sources.py "$work_dir"
