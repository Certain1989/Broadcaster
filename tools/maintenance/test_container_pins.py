# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
import contextlib
import datetime as dt
import io
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import container_pins as pins

OLD = "sha256:" + "a" * 64
NEW = "sha256:" + "b" * 64
CHILDREN = {"amd64": "sha256:" + "c" * 64, "arm64": "sha256:" + "d" * 64}


def index(digest, architectures=("amd64", "arm64")):
    return {"digest": digest, "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{"digest": CHILDREN[arch],
                           "platform": {"os": "linux", "architecture": arch}}
                          for arch in architectures]}


def lookup(ref):
    digest = ref.rsplit("@", 1)[-1]
    if digest in CHILDREN.values():
        return {"digest": digest, "mediaType": "application/vnd.oci.image.manifest.v1+json"}
    return index(OLD if digest == OLD else NEW)


class ContainerPinsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.workflows = self.root / ".github/workflows"
        self.workflows.mkdir(parents=True)
        for path, jobs in pins.NATIVE.items():
            text = "jobs:\n"
            for job in jobs:
                text += f"  {job}:\n    container:\n      image: {pins.FEDORA}@{OLD}\n"
            if path in pins.PACKAGING:
                text += f"  flatpak:\n    container:\n      image: {pins.FEDORA}@{OLD}\n"
            (self.workflows / path).write_text(text)
        for path, jobs in pins.OSTREE.items():
            (self.workflows / path).write_text("jobs:\n" + "".join(
                f"  {job}:\n    container:\n      image: {pins.FEDORA}@{OLD}\n" for job in jobs))
        self.addCleanup(patch.stopall)
        patch.object(pins, "lifecycle", return_value=0).start()

    def edit(self, path, old, new):
        file = self.workflows / path
        file.write_text(file.read_text().replace(old, new))

    def test_shared_pins_and_native_mismatch(self):
        self.assertEqual(len(pins.shared_pins(self.root)), 1)
        self.edit("ci-fast.yaml", OLD, NEW)
        with self.assertRaises(ValueError):
            pins.shared_pins(self.root)

    def test_ostree_candidate_and_monitor_match_native(self):
        for path, jobs in pins.OSTREE.items():
            (self.workflows / path).write_text("jobs:\n" + "".join(
                f"  {job}:\n    container:\n      image: {pins.FEDORA}@{OLD}\n" for job in jobs))
        self.assertEqual(len(pins.shared_pins(self.root)), 1)
        self.edit("ostree-ci.yml", OLD, NEW)
        with self.assertRaises(ValueError):
            pins.shared_pins(self.root)

    def test_packaging_mismatch(self):
        self.edit("release.yaml", pins.FEDORA + "@" + OLD, pins.FEDORA + "@" + NEW)
        with self.assertRaises(ValueError):
            pins.shared_pins(self.root)

    def test_missing_qualification_workflow_rejected(self):
        (self.workflows / "ostree-ci.yml").unlink()
        with self.assertRaises(OSError):
            pins.shared_pins(self.root)

    def test_rolling_packaging_rejected(self):
        self.edit("ci.yaml", pins.FEDORA + "@" + OLD,
                  "registry.opensuse.org/opensuse/tumbleweed:latest@" + OLD)
        with self.assertRaises(ValueError):
            pins.shared_pins(self.root)

    def test_reject_unpinned_or_unapproved(self):
        for invalid in (pins.FEDORA, "quay.io/other/fedora:45@" + OLD,
                        "quay.io/fedora/fedora:rawhide@" + OLD):
            file = self.workflows / "ci-fast.yaml"
            file.write_text(f"jobs:\n  fast:\n    container:\n      image: {invalid}\n")
            with self.assertRaises(ValueError):
                pins.shared_pins(self.root)

    def test_reject_decoy_image_outside_container(self):
        file = self.workflows / "ci-fast.yaml"
        file.write_text(f"jobs:\n  fast:\n    container: archlinux:latest\n"
                        f"    env:\n      image: {pins.FEDORA}@{OLD}\n")
        with self.assertRaises(ValueError):
            pins.shared_pins(self.root)

    def test_reject_single_arch_wrong_digest_and_duplicate(self):
        for bad in (index(OLD, ("amd64",)), index(NEW), index(OLD, ("amd64", "arm64", "arm64"))):
            with self.assertRaises(ValueError):
                pins.index_details(bad, OLD)
        bad = index(OLD)
        bad["manifests"][1]["digest"] = CHILDREN["amd64"]
        with self.assertRaises(ValueError):
            pins.index_details(bad)

    def test_reject_malformed_platform(self):
        bad = index(OLD)
        bad["manifests"][0]["platform"] = "linux/amd64"
        with self.assertRaises(ValueError):
            pins.index_details(bad)

    def test_drift_is_informational(self):
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.check(self.root, lookup), 0)
        self.assertIn("Digest drift: yes", out.getvalue())

    def test_missing_pin_still_reports_candidate(self):
        def missing(ref):
            if ref.endswith(OLD):
                raise subprocess.CalledProcessError(1, ["docker"])
            return lookup(ref)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.check(self.root, missing), 1)
        self.assertIn(NEW, out.getvalue())

    def test_unavailable_latest_is_failure(self):
        def missing(ref):
            if "@" not in ref:
                raise subprocess.TimeoutExpired(["docker"], 15)
            return lookup(ref)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pins.check(self.root, missing), 1)

    def test_missing_or_invalid_child_is_failure(self):
        def missing(ref):
            if ref.endswith(CHILDREN["arm64"]):
                raise subprocess.CalledProcessError(1, ["docker"])
            return lookup(ref)
        def wrong(ref):
            if ref.endswith(CHILDREN["amd64"]):
                return lookup("@" + CHILDREN["arm64"])
            return lookup(ref)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pins.check(self.root, missing), 1)
            self.assertEqual(pins.check(self.root, wrong), 1)


class LifecycleTests(unittest.TestCase):
    def test_warning_and_expiry(self):
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pins.lifecycle(pins.FEDORA_EOL - dt.timedelta(days=91)), 0)
            for days in (90, 60, 30, 0, -1):
                self.assertEqual(pins.lifecycle(pins.FEDORA_EOL - dt.timedelta(days=days)), 1)


if __name__ == "__main__":
    unittest.main()
