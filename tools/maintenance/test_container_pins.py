# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
import contextlib
import io
import subprocess
import tempfile
import unittest
from pathlib import Path

import container_pins as pins

OLD = "sha256:" + "a" * 64
NEW = "sha256:" + "b" * 64


def index(digest, architectures=("amd64", "arm64")):
    return {"digest": digest, "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [{"digest": "sha256:" + "c" * 64,
                           "platform": {"os": "linux", "architecture": arch}}
                          for arch in architectures]}


class ContainerPinsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        for path in pins.WORKFLOWS:
            file = self.root / path
            file.parent.mkdir(parents=True, exist_ok=True)
            file.write_text("    image: " + pins.IMAGE + ":latest@" + OLD + "\n")

    def test_shared_pin_and_mismatch(self):
        self.assertTrue(pins.shared_pin(self.root).endswith(OLD))
        file = self.root / pins.WORKFLOWS[1]
        file.write_text(file.read_text().replace(OLD, NEW))
        with self.assertRaises(ValueError):
            pins.shared_pin(self.root)

    def test_reject_unpinned(self):
        (self.root / pins.WORKFLOWS[0]).write_text("image: " + pins.IMAGE + ":latest\n")
        with self.assertRaises(ValueError):
            pins.shared_pin(self.root)

    def test_reject_single_arch_and_wrong_digest(self):
        with self.assertRaises(ValueError):
            pins.index_digest(index(OLD, ("amd64",)))
        with self.assertRaises(ValueError):
            pins.index_digest(index(OLD), NEW)

    def test_drift_is_informational(self):
        def lookup(ref):
            return index(OLD if ref.endswith(OLD) else NEW)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.check(self.root, lookup), 0)
        self.assertIn("Digest drift: yes", out.getvalue())

    def test_missing_pin_still_reports_candidate(self):
        def lookup(ref):
            if ref.endswith(OLD):
                raise subprocess.CalledProcessError(1, ["docker"])
            return index(NEW)
        with contextlib.redirect_stdout(io.StringIO()) as out:
            self.assertEqual(pins.check(self.root, lookup), 1)
        self.assertIn(NEW, out.getvalue())

    def test_unavailable_latest_is_failure(self):
        def lookup(ref):
            if ref.endswith(":latest"):
                raise subprocess.TimeoutExpired(["docker"], 30)
            return index(OLD)
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(pins.check(self.root, lookup), 1)


if __name__ == "__main__":
    unittest.main()
