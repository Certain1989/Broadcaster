# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Read-only availability, drift and lifecycle check for CI builders."""
import datetime as dt
import json
import re
import subprocess
from pathlib import Path

FEDORA = "quay.io/fedora/fedora:45"
BRIDGE = "registry.opensuse.org/opensuse/tumbleweed:latest"
# Fedora release-common 45-14, 2026-10-23: date matches official schedule.
FEDORA_EOL = dt.date(2027, 12, 8)
NATIVE = {"ci-fast.yaml": ("fast",),
          "ci.yaml": ("rust", "native-guide_mapping", "native-integrated"),
          "release.yaml": ("source-check",),
          "epg-capacity.yaml": ("importer-capacity",),
          "rustsec-weekly.yml": ("rustsec",)}
PACKAGING = ("ci.yaml", "release.yaml")
OSTREE = {"ostree-source-probe.yml": ("fedora", "abi", "sandbox"), "container-pins.yml": ("ostree", "host-tools")}
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
REQUIRED = {"amd64", "arm64"}
INDEX_TYPES = {"application/vnd.oci.image.index.v1+json",
               "application/vnd.docker.distribution.manifest.list.v2+json"}
MANIFEST_TYPES = {"application/vnd.oci.image.manifest.v1+json",
                  "application/vnd.docker.distribution.manifest.v2+json"}


def job_pin(root, path, job, allowed):
    source = (root / ".github/workflows" / path).read_text(encoding="utf-8")
    # The repository uses literal job/container keys. Reject unsupported
    # formatting rather than silently accepting an unverified reference.
    sections = re.findall(r"^  " + re.escape(job) + r":\s*\n(.*?)(?=^  \S|\Z)",
                          source, re.MULTILINE | re.DOTALL)
    if len(sections) != 1:
        raise ValueError(f"Missing or duplicate job: {path}/{job}")
    section = sections[0]
    containers = re.findall(r"^    container:[ \t]*\n(.*?)(?=^    \S|\Z)",
                            section, re.MULTILINE | re.DOTALL)
    if len(containers) != 1 or len(re.findall(r"^    container:", section, re.MULTILINE)) != 1:
        raise ValueError(f"Missing, duplicate or nonliteral container: {path}/{job}")
    refs = re.findall(r"^      image: (\S+)$", containers[0], re.MULTILINE)
    if len(refs) != 1 or not any(re.fullmatch(re.escape(image) + "@" + DIGEST.pattern,
                                               refs[0]) for image in allowed):
        raise ValueError(f"Missing or invalid image pin: {path}/{job}")
    return refs[0]


def shared_pins(root):
    native = {job_pin(root, path, job, (FEDORA,))
              for path, jobs in NATIVE.items() for job in jobs}
    packaging = {job_pin(root, path, "flatpak", (FEDORA, BRIDGE)) for path in PACKAGING}
    # Candidate producers/consumers and host observations must share the
    # native Fedora pin whenever their workflows are present.
    construction = set()
    for path, jobs in OSTREE.items():
        if (root / ".github/workflows" / path).exists():
            construction.update(job_pin(root, path, job, (FEDORA,)) for job in jobs)
    if construction - native:
        raise ValueError("OSTree construction/monitor and native Fedora pins differ")
    if len(native) != 1 or len(packaging) != 1:
        raise ValueError("Native or CI/release packaging pins differ")
    native_pin, packaging_pin = next(iter(native)), next(iter(packaging))
    if packaging_pin.startswith(FEDORA + "@") and packaging_pin != native_pin:
        raise ValueError("Fedora native and packaging pins differ")
    return sorted(native | packaging)


def inspect(ref):
    result = subprocess.run(
        ["docker", "buildx", "imagetools", "inspect", ref,
         "--format", "{{json .Manifest}}"],
        check=True, capture_output=True, text=True, timeout=15,
    )
    return json.loads(result.stdout)


def valid_digest(digest):
    return isinstance(digest, str) and DIGEST.fullmatch(digest) is not None


def index_details(index, expected=None):
    if not isinstance(index, dict) or index.get("mediaType") not in INDEX_TYPES:
        raise ValueError("Expected multi-architecture image index")
    digest = index.get("digest")
    if not valid_digest(digest) or (expected is not None and digest != expected):
        raise ValueError("Missing or unexpected index digest")
    manifests = index.get("manifests")
    if not isinstance(manifests, list):
        raise ValueError("Missing image descriptors")
    platforms = {}
    seen = set()
    for entry in manifests:
        if not isinstance(entry, dict) or not valid_digest(entry.get("digest")):
            raise ValueError("Invalid image descriptor")
        if entry["digest"] in seen:
            raise ValueError("Duplicate image descriptor digest")
        seen.add(entry["digest"])
        platform = entry.get("platform")
        if not isinstance(platform, dict) or not all(isinstance(platform.get(k), str)
                                                    and platform[k] for k in ("os", "architecture")):
            raise ValueError("Invalid image platform")
        arch = platform["architecture"]
        if platform["os"] == "linux" and arch in REQUIRED:
            if arch in platforms:
                raise ValueError("Duplicate required platform or child digest")
            platforms[arch] = entry["digest"]
    if set(platforms) != REQUIRED:
        raise ValueError("Image index lacks linux/amd64 or linux/arm64")
    return digest, platforms


def verify_children(repository, platforms, lookup):
    for arch, digest in sorted(platforms.items()):
        child = lookup(repository + "@" + digest)
        if (not isinstance(child, dict) or child.get("digest") != digest
                or child.get("mediaType") not in MANIFEST_TYPES):
            raise ValueError("Invalid or unavailable child manifest: " + arch)


def lifecycle(today=None):
    remaining = (FEDORA_EOL - (today or dt.datetime.now(dt.timezone.utc).date())).days
    print(f"Fedora 45 scheduled EOL: {FEDORA_EOL}; {remaining} days remaining")
    if remaining <= 90:
        print("Qualify a supported successor before EOL; no automatic migration.")
        return 1
    return 0


def check(root, lookup=inspect):
    failed = lifecycle()
    for pin in shared_pins(root):
        tag, expected = pin.rsplit("@", 1)
        repository = tag.rsplit(":", 1)[0]
        latest = None
        try:
            candidate, _ = index_details(lookup(tag))
            _, platforms = index_details(lookup(repository + "@" + candidate), candidate)
            verify_children(repository, platforms, lookup)
            latest = candidate
            print("Current dual-architecture candidate:", repository + "@" + latest)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print("Latest image inspection failed:", tag, type(exc).__name__)
            failed = 1
        try:
            _, platforms = index_details(lookup(pin), expected)
            verify_children(repository, platforms, lookup)
            print("Pinned dual-architecture manifests available:", pin)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            print("Pinned image inspection failed:", tag, type(exc).__name__)
            failed = 1
        if latest is not None:
            print("Digest drift:", "yes" if latest != expected else "no")
    return failed


if __name__ == "__main__":
    try:
        raise SystemExit(check(Path(__file__).resolve().parents[2]))
    except (OSError, ValueError) as exc:
        print("Container pin configuration invalid:", exc)
        raise SystemExit(1)
