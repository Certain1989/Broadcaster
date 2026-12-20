# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
import contextlib
import copy
import datetime as dt
import io
import json
import shutil
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import container_pins as pins

ROOT = Path(__file__).resolve().parents[2]
OLD = "sha256:" + "a" * 64
NEW = "sha256:" + "b" * 64
CHILDREN = {"amd64": "sha256:" + "c" * 64, "arm64": "sha256:" + "d" * 64}
CONFIG = "sha256:" + "e" * 64
LAYER = "sha256:" + "f" * 64
INDEX_TYPE = "application/vnd.oci.image.index.v1+json"
CHILD_TYPE = "application/vnd.oci.image.manifest.v1+json"
PLATFORMS = {arch: {"manifest": digest, "size": 500,
                    "config": {"digest": CONFIG, "size": 100},
                    "layers": [{"digest": LAYER, "size": 1000}]}
             for arch, digest in CHILDREN.items()}


def index(digest, architectures=("amd64", "arm64")):
    return digest, 1000, {"schemaVersion": 2, "mediaType": INDEX_TYPE,
                          "manifests": [{"digest": CHILDREN[arch], "size": 500,
                                         "mediaType": CHILD_TYPE,
                                         "platform": {"os": "linux", "architecture": arch}}
                                        for arch in architectures]}


def source_digest(index_digest):
    return "sha256:1" + index_digest.removeprefix("sha256:")[1:]


def lookup(repository, ref):
    if ref in CHILDREN.values() or ref.startswith("sha256:1"):
        return ref, 500, {"schemaVersion": 2, "mediaType": CHILD_TYPE,
                          "config": {"digest": CONFIG, "size": 100},
                          "layers": [{"digest": LAYER, "size": 1000}]}
    return index(NEW if ref == "45" else ref)


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    raw = (json.dumps(value, sort_keys=True) + "\n").encode()
    path.write_bytes(raw)
    return pins.sha256(raw)


def entry(root, digest=OLD, qualified=True):
    item = {"index": digest, "origin": f"{pins.ORIGIN}@{digest}",
            "acquisition": f"{pins.ORIGIN}@{digest}", "execution": f"{pins.MIRROR}@{digest}",
            "platforms": copy.deepcopy(PLATFORMS), "publication": None}
    if qualified:
        stamp = "2026-12-19T13:00:00Z"
        artifact = f"{pins.MIRROR}@{source_digest(digest)}"
        source = write_json(pins.receipt_path(root, digest, "-sources.json"), {
            "index": digest, "distribution": "Synthetic test distribution only",
            "packages": [{"filename": "example-1-1.src.rpm", "sha256": CONFIG,
                          "url": "https://example.invalid/example-1-1.src.rpm"}]})
        receipt = write_json(pins.receipt_path(root, digest, ".json"), {
            **{key: item[key] for key in ("index", "origin", "acquisition", "execution")},
            "verified_at": stamp, "copy_tool": "skopeo version 1.24.0",
            "provenance": "Synthetic provenance only", "redistribution": "Synthetic source disposition only",
            "sources": source, "source_artifact": artifact, "cold_pulls": {arch: {"child": child,
                "run": "https://github.com/Certain1989/Broadcaster/actions/runs/0/job/0"}
                for arch, child in CHILDREN.items()}})
        item["publication"] = {"verified_at": stamp, "receipt": receipt, "sources": source,
                               "source_artifact": artifact}
    return item


class ContainerPinsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.workflows = self.root / ".github/workflows"
        shutil.copytree(ROOT / ".github/workflows", self.workflows)
        self.doc = {"schema_version": 1, "release": 45, "current": entry(self.root),
                    "rollback": None, "candidate": None}
        self.save()
        self.addCleanup(patch.stopall)
        patch.object(pins, "lifecycle", return_value=0).start()

    def save(self):
        write_json(self.root / pins.LOCK, self.doc)

    def edit(self, path, old, new):
        file = self.workflows / path
        text = file.read_text()
        self.assertIn(old, text)
        file.write_text(text.replace(old, new, 1))

    def test_exact_shared_pin_and_producer_coverage(self):
        self.assertEqual(pins.shared_pins(self.root), [f"{pins.MIRROR}@{OLD}"])
        self.assertEqual(sum(map(len, pins.all_consumers().values())), 12)
        self.assertEqual(pins.resolve(self.root, lookup), f"{pins.MIRROR}@{OLD}")

    def test_missing_and_malformed_lock_fail(self):
        path = self.root / pins.LOCK
        path.unlink()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        path.write_text('{"current": 1, "current": 2}')
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        path.write_text('{bad json')
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_unqualified_lock_and_missing_receipt_fail(self):
        self.doc["current"]["publication"] = None
        self.save()
        self.assertEqual(pins.read_lock(self.root, qualified=False)["current"]["index"], OLD)
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        self.doc["current"] = entry(self.root)
        self.save()
        pins.receipt_path(self.root, OLD, ".json").unlink()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_changed_receipt_or_source_bytes_fail(self):
        for suffix in (".json", "-sources.json"):
            self.doc["current"] = entry(self.root)
            self.save()
            path = pins.receipt_path(self.root, OLD, suffix)
            path.write_bytes(path.read_bytes() + b" ")
            with self.assertRaises(ValueError):
                pins.resolve(self.root, lookup)

    def test_invalid_repo_index_platform_child_and_descriptor(self):
        variants = [
            ("execution", "ghcr.io/wrong/repo@" + OLD),
            ("execution", pins.MIRROR + ":latest"),
            ("origin", "quay.io/other/fedora@" + OLD),
            ("acquisition", "docker.io/library/fedora@" + OLD),
            ("index", NEW),
            ("platforms", {"amd64": PLATFORMS["amd64"]}),
            ("platforms", {"amd64": PLATFORMS["amd64"], "arm64": PLATFORMS["amd64"]}),
        ]
        original = self.doc["current"]
        for key, value in variants:
            self.doc["current"] = {**original, key: value}
            self.save()
            with self.subTest(key=key, value=value), self.assertRaises(ValueError):
                pins.resolve(self.root, lookup)
        self.doc["current"] = copy.deepcopy(original)
        self.doc["current"]["platforms"]["arm64"]["config"]["size"] = 999
        self.save()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_wrong_release_and_unknown_field_fail(self):
        self.doc["release"] = 46
        self.save()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        self.doc["release"] = 45
        self.doc["override"] = "latest"
        self.save()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_literal_and_inconsistent_consumer_rejected(self):
        for file in pins.all_consumers():
            # Each workflow is tested independently, covering every workflow type.
            with self.subTest(file=file):
                path = self.workflows / file
                good = path.read_text()
                path.write_text(good.replace(pins.IMAGE_EXPRESSION, pins.ORIGIN + "@" + OLD, 1))
                with self.assertRaises(ValueError):
                    pins.resolve(self.root, lookup)
                path.write_text(good.replace(pins.IMAGE_EXPRESSION, "${{ inputs.image }}", 1))
                with self.assertRaises(ValueError):
                    pins.resolve(self.root, lookup)
                path.write_text(good)

    def test_missing_needs_and_failed_resolver_bypass_rejected(self):
        self.edit("ci-fast.yaml", "    needs: fedora-image", "    needs: other")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        self.edit("ci-fast.yaml", "    needs: other", "    needs: fedora-image\n    if: always()")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_resolver_override_and_write_permission_rejected(self):
        self.edit("ci-fast.yaml", "    permissions:\n      contents: read", "    permissions:\n      contents: write")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        self.edit("ci-fast.yaml", "    permissions:\n      contents: write", "    permissions:\n      contents: read\n    with:\n      checkout-pr-head: true")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_unexpected_consumer_and_reusable_override_rejected(self):
        p = self.workflows / "new.yaml"
        p.write_text("jobs:\n  extra:\n    container: fedora:latest\n")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)
        p.unlink()
        self.edit("ci.yaml", "    uses: ./.github/workflows/ostree-ci.yml", "    uses: ./.github/workflows/ostree-ci.yml\n    with:\n      image: latest")
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_missing_qualification_workflow_rejected(self):
        (self.workflows / "ostree-ci.yml").unlink()
        with self.assertRaises(ValueError):
            pins.resolve(self.root, lookup)

    def test_upstream_disappearance_is_independent(self):
        calls = []
        def offline_upstream(repo, ref):
            calls.append(repo)
            if repo == pins.ORIGIN:
                raise OSError("manifest unavailable")
            return lookup(repo, ref)
        self.assertEqual(pins.resolve(self.root, offline_upstream), f"{pins.MIRROR}@{OLD}")
        self.assertEqual(set(calls), {pins.MIRROR})
        status, observations = pins.check(self.root, offline_upstream)
        self.assertEqual(status, 0)
        self.assertEqual({x["key"]: x["status"] for x in observations},
                         {"flatpak-builder-image": "pass", "fedora-upstream-image": "fail"})

    def test_mirror_loss_still_observes_upstream(self):
        def missing(repo, ref):
            if repo == pins.MIRROR:
                raise OSError("manifest unavailable")
            return lookup(repo, ref)
        with self.assertRaises(OSError):
            pins.resolve(self.root, missing)
        status, observations = pins.check(self.root, missing)
        self.assertEqual(status, 1)
        self.assertEqual({x["key"]: x["status"] for x in observations},
                         {"flatpak-builder-image": "fail", "fedora-upstream-image": "pass"})

    def test_source_reference_must_match_receipt(self):
        for artifact in ("ghcr.io/wrong/repo@" + source_digest(OLD), pins.MIRROR + ":latest",
                         f"{pins.MIRROR}@{source_digest(NEW)}", f"{pins.MIRROR}@{OLD}"):
            with self.subTest(artifact=artifact):
                self.doc["current"]["publication"]["source_artifact"] = artifact
                self.save()
                with self.assertRaisesRegex(ValueError, "source artifact"):
                    pins.read_lock(self.root)

    def test_observe_rejects_missing_or_mismatched_source_for_each_published_role(self):
        candidate = "sha256:" + "9" * 64
        self.doc["rollback"] = entry(self.root, NEW)
        self.doc["candidate"] = entry(self.root, candidate)
        self.save()
        self.assertEqual(pins.check(self.root, lookup)[0], 0)
        for digest in (OLD, NEW, candidate):
            for missing in (True, False):
                def broken(repo, ref):
                    if repo == pins.MIRROR and ref == source_digest(digest):
                        if missing:
                            raise OSError("source manifest unavailable")
                        return lookup(repo, source_digest("sha256:" + "2" * 64))
                    return lookup(repo, ref)

                with self.subTest(digest=digest, missing=missing):
                    self.assertEqual(pins.resolve(self.root, broken), f"{pins.MIRROR}@{OLD}")
                    status, observations = pins.check(self.root, broken)
                    self.assertEqual(status, 1)
                    self.assertEqual({row["key"]: row["status"] for row in observations},
                                     {"flatpak-builder-image": "fail", "fedora-upstream-image": "pass"})

    def test_release_resolver_rejects_a_broader_trigger(self):
        release = self.workflows / "release.yaml"
        source = release.read_text()
        start = source.index("    if: ", source.index("  fedora-image:\n"))
        end = source.index("\n", start)
        release.write_text(source[:start] + "    if: true" + source[end:])
        with self.assertRaisesRegex(ValueError, "Invalid resolver"):
            pins.validate_workflows(self.root)

    def test_mirror_wrong_index_missing_arch_wrong_child_and_size_fail(self):
        for broken in (index(NEW), index(OLD, ("amd64",)), index(OLD, ("amd64", "arm64", "arm64"))):
            def wrong(repo, ref):
                return broken if ref == OLD else lookup(repo, ref)
            with self.assertRaises(ValueError):
                pins.resolve(self.root, wrong)
        for broken in (412, 503):
            def wrong_size(repo, ref):
                digest, size, obj = lookup(repo, ref)
                return (digest, broken, obj) if ref == CHILDREN["amd64"] else (digest, size, obj)
            with self.assertRaises(ValueError):
                pins.resolve(self.root, wrong_size)
        def wrong_layer(repo, ref):
            digest, size, obj = lookup(repo, ref)
            if ref == CHILDREN["amd64"]:
                obj["layers"][0]["digest"] = OLD
            return digest, size, obj
        with self.assertRaises(ValueError):
            pins.resolve(self.root, wrong_layer)

    def test_malformed_platform_rejected(self):
        def bad(repo, ref):
            digest, size, obj = lookup(repo, ref)
            if ref == OLD:
                obj["manifests"][0]["platform"] = "linux/amd64"
            return digest, size, obj
        with self.assertRaises(ValueError):
            pins.resolve(self.root, bad)

    def test_retirement_rejects_all_protected_and_wrong_repository(self):
        self.doc["rollback"] = entry(self.root, NEW)
        candidate = "sha256:" + "9" * 64
        self.doc["candidate"] = entry(self.root, candidate, qualified=False)
        self.save()
        lock = pins.read_lock(self.root)
        for ref in (f"{pins.MIRROR}@{OLD}", f"{pins.MIRROR}@{NEW}", f"{pins.MIRROR}@{candidate}",
                    f"ghcr.io/wrong/repo@{OLD}", f"{pins.MIRROR}:latest"):
            with self.assertRaises(ValueError):
                pins.retirement_check(lock, ref)
        pins.retirement_check(lock, f"{pins.MIRROR}@sha256:" + "8" * 64)
        self.doc["candidate"] = entry(self.root, candidate)
        self.save()
        lock = pins.read_lock(self.root)
        for digest in (OLD, NEW, candidate):
            with self.subTest(source=digest):
                with self.assertRaises(ValueError):
                    pins.retirement_check(lock, f"{pins.MIRROR}@{source_digest(digest)}")
        self.doc["candidate"] = copy.deepcopy(self.doc["current"])
        self.save()
        with self.assertRaises(ValueError):
            pins.read_lock(self.root)


class LifecycleTests(unittest.TestCase):
    def test_warning_and_expiry(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pins.lifecycle(pins.FEDORA_EOL - dt.timedelta(days=91)), 0)
            for days in (90, 60, 30, 0, -1):
                self.assertEqual(pins.lifecycle(pins.FEDORA_EOL - dt.timedelta(days=days)), 1)


if __name__ == "__main__":
    unittest.main()
