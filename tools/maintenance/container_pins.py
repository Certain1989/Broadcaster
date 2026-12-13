# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Read-only availability and drift check for the shared Flatpak builder."""
import json
import re
import subprocess
from pathlib import Path

IMAGE = "registry.opensuse.org/opensuse/tumbleweed"
WORKFLOWS = (".github/workflows/ci.yaml", ".github/workflows/release.yaml")
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
REQUIRED = {"amd64", "arm64"}


def shared_pin(root):
    pins = []
    for path in WORKFLOWS:
        lines = (root / path).read_text(encoding="utf-8").splitlines()
        refs = [line.strip().split(": ", 1)[1] for line in lines
                if line.strip().startswith("image: " + IMAGE + ":")]
        if len(refs) != 1 or not re.fullmatch(
                re.escape(IMAGE) + r":[a-zA-Z0-9_.-]+@sha256:[0-9a-f]{64}", refs[0]):
            raise ValueError("Missing or invalid Tumbleweed pin in " + path)
        pins.append(refs[0])
    if pins[0] != pins[1]:
        raise ValueError("CI and release Tumbleweed pins differ")
    return pins[0]


def inspect(ref):
    result = subprocess.run(
        ["docker", "buildx", "imagetools", "inspect", ref,
         "--format", "{{json .Manifest}}"],
        check=True, capture_output=True, text=True, timeout=30,
    )
    return json.loads(result.stdout)


def index_digest(index, expected=None):
    if not isinstance(index, dict):
        raise ValueError("Expected image index")
    digest = index.get("digest")
    if not isinstance(digest, str) or not DIGEST.fullmatch(digest):
        raise ValueError("Missing valid index digest")
    if expected is not None and digest != expected:
        raise ValueError("Unexpected index digest")
    if index.get("mediaType") not in (
            "application/vnd.oci.image.index.v1+json",
            "application/vnd.docker.distribution.manifest.list.v2+json"):
        raise ValueError("Expected multi-architecture image index")
    manifests = index.get("manifests")
    if not isinstance(manifests, list):
        raise ValueError("Missing image descriptors")
    platforms = set()
    for entry in manifests:
        if not isinstance(entry, dict):
            raise ValueError("Invalid image descriptor")
        platform = entry.get("platform") or {}
        if platform.get("os") == "linux" and platform.get("architecture") in REQUIRED:
            child = entry.get("digest")
            if not isinstance(child, str) or not DIGEST.fullmatch(child):
                raise ValueError("Invalid platform digest")
            platforms.add(platform["architecture"])
    if platforms != REQUIRED:
        raise ValueError("Image index lacks linux/amd64 or linux/arm64")
    return digest


def check(root, lookup=inspect):
    pin = shared_pin(root)
    expected = pin.rsplit("@", 1)[1]
    latest = None
    try:
        latest = index_digest(lookup(IMAGE + ":latest"))
        # Resolve the candidate by immutable digest, not a second mutable tag.
        index_digest(lookup(IMAGE + "@" + latest), latest)
        print("Current dual-architecture candidate:", IMAGE + "@" + latest)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        print("Latest image inspection failed:", type(exc).__name__)
        latest = None
    try:
        index_digest(lookup(pin), expected)
    except (OSError, ValueError, subprocess.SubprocessError) as exc:
        print("Pinned image inspection failed:", type(exc).__name__)
        return 1
    print("Pinned dual-architecture manifest available:", pin)
    if latest is None:
        return 1
    print("Digest drift:", "yes" if latest != expected else "no")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(check(Path(__file__).resolve().parents[2]))
    except (OSError, ValueError) as exc:
        print("Container pin configuration invalid:", exc)
        raise SystemExit(1)
