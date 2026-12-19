# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Read-only acquisition/retention evidence; does not publish or delete images."""
import argparse
import hashlib
import json
from pathlib import Path

import container_pins as pins


def blobs(entry):
    """Deduplicate child manifests, configs and layers by content digest."""
    result = {}
    for platform in entry["platforms"].values():
        descriptors = [{"digest": platform["manifest"], "size": platform["size"]},
                       platform["config"], *platform["layers"]]
        for descriptor in descriptors:
            digest, size = descriptor["digest"], descriptor["size"]
            pins.require(result.setdefault(digest, size) == size, "Conflicting content sizes")
    return result


def registry_evidence(entry, retained, lookup=None):
    repository, digest = (entry["execution"] if retained else entry["acquisition"]).split("@")
    actual, platforms = pins.read_index(repository, digest, lookup or pins.Registry())
    pins.require(actual == digest and entry["platforms"] == platforms, "Registry identity differs from lock")
    return {"reference": repository + "@" + digest, "platforms": platforms,
            "unique_child_manifest_config_layer_bytes": sum(blobs(entry).values())}


def verify_layout(entry, layout):
    """Hash every required OCI blob from a fresh preserved-digest Skopeo copy."""
    index_digest = entry["index"]
    layout_index = pins.decode_json((layout / "index.json").read_bytes())
    pins.require(isinstance(layout_index, dict) and layout_index.get("schemaVersion") == 2,
                 "Invalid OCI layout index")
    manifests = layout_index.get("manifests")
    pins.require(isinstance(manifests, list) and len(manifests) == 1, "Expected single copied index")
    desc = pins.descriptor_from_registry(manifests[0])
    pins.require(desc["digest"] == index_digest and manifests[0].get("mediaType") in pins.INDEX_TYPES,
                 "OCI layout did not retain the exact index")
    required = blobs(entry)
    pins.require(index_digest not in required, "Index collides with child object")
    required[index_digest] = desc["size"]
    for digest, expected_size in required.items():
        path = layout / "blobs" / "sha256" / digest.split(":")[1]
        pins.require(path.is_file() and not path.is_symlink() and path.stat().st_size == expected_size,
                     "Missing/incorrect blob: " + digest)
        hashed = hashlib.sha256()
        with path.open("rb") as stream:
            for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                hashed.update(chunk)
        pins.require("sha256:" + hashed.hexdigest() == digest, "Blob digest mismatch: " + digest)
    # Verify the exact copied index and manifest graph, not merely file presence.
    def lookup(_repository, ref):
        path = layout / "blobs" / "sha256" / ref.split(":")[1]
        with path.open("rb") as stream:
            raw = stream.read(pins.MAX_JSON + 1)
        return pins.sha256(raw), len(raw), pins.decode_json(raw)
    actual, platforms = pins.read_index(pins.MIRROR, index_digest, lookup)
    pins.require(actual == index_digest and platforms == entry["platforms"], "Copied graph differs from lock")
    return {"index": index_digest, "verified_objects": len(required), "verified_bytes": sum(required.values())}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("acquisition", "retained", "verify-layout", "footprint"))
    parser.add_argument("--role", choices=("current", "rollback", "candidate"), default="current")
    parser.add_argument("--layout", type=Path)
    args = parser.parse_args()
    try:
        lock = pins.read_lock(Path(__file__).resolve().parents[2], qualified=False)
        if args.command == "footprint":
            distinct = {}
            for entry in lock.values():
                if isinstance(entry, dict):
                    for digest, size in blobs(entry).items():
                        pins.require(distinct.setdefault(digest, size) == size, "Conflicting content size")
            result = {"unique_child_manifest_config_layer_bytes": sum(distinct.values()),
                      "unique_objects": len(distinct),
                      "note": "Descriptor accounting, excludes index bytes and registry metadata; not billed storage"}
        else:
            entry = lock[args.role]
            pins.require(entry is not None, "Requested role is absent")
            if args.command == "verify-layout":
                pins.require(args.layout is not None, "Provide the fresh OCI layout path")
                result = verify_layout(entry, args.layout)
            else:
                result = registry_evidence(entry, args.command == "retained")
        print(json.dumps(result, indent=2, sort_keys=True))
    except (OSError, ValueError, TypeError, KeyError) as exc:
        parser.exit(1, f"Retention evidence failed: {type(exc).__name__}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
