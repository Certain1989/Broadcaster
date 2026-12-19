# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
import copy
import json
import tempfile
import unittest
from pathlib import Path

import container_pins as pins
import fedora_image_retention as retention


class RetentionEvidenceTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.layout = Path(temp.name)
        self.directory = self.layout / "blobs" / "sha256"
        self.directory.mkdir(parents=True)
        layer = self.put(b"compressed layer fixture")
        config = self.put(b"configuration fixture")
        self.platforms = {}
        index = {"schemaVersion": 2, "mediaType": "application/vnd.oci.image.index.v1+json",
                 "manifests": []}
        for arch in ("amd64", "arm64"):
            child = self.put({"schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
                              "config": config, "layers": [layer], "annotations": {"test": arch}})
            index["manifests"].append({**child, "mediaType": "application/vnd.oci.image.manifest.v1+json",
                                       "platform": {"os": "linux", "architecture": arch}})
            self.platforms[arch] = {"manifest": child["digest"], "size": child["size"],
                                    "config": config, "layers": [layer]}
        self.index = self.put(index)
        (self.layout / "index.json").write_text(json.dumps({
            "schemaVersion": 2, "manifests": [{**self.index, "mediaType": index["mediaType"]}]}))
        self.entry = {"index": self.index["digest"], "platforms": self.platforms}

    def put(self, value):
        raw = value if isinstance(value, bytes) else json.dumps(value).encode()
        digest = pins.sha256(raw)
        (self.directory / digest.split(":")[1]).write_bytes(raw)
        return {"digest": digest, "size": len(raw)}

    def test_graph_and_deduplication(self):
        self.assertEqual(len(retention.blobs(self.entry)), 4)
        result = retention.verify_layout(self.entry, self.layout)
        self.assertEqual(result["verified_objects"], 5)
        self.assertEqual(result["verified_bytes"], sum(p.stat().st_size for p in self.directory.iterdir()))

    def test_same_size_corrupt_blob_refused(self):
        path = self.directory / self.platforms["amd64"]["layers"][0]["digest"].split(":")[1]
        path.write_bytes(b"x" * path.stat().st_size)
        with self.assertRaises(ValueError):
            retention.verify_layout(self.entry, self.layout)

    def test_missing_blob_refused(self):
        path = self.directory / self.platforms["arm64"]["manifest"].split(":")[1]
        path.unlink()
        with self.assertRaises(ValueError):
            retention.verify_layout(self.entry, self.layout)

    def test_wrong_index_refused(self):
        entry = {**self.entry, "index": "sha256:" + "f" * 64}
        with self.assertRaises(ValueError):
            retention.verify_layout(entry, self.layout)

    def test_wrong_graph_refused(self):
        entry = copy.deepcopy(self.entry)
        entry["platforms"]["amd64"], entry["platforms"]["arm64"] = (
            entry["platforms"]["arm64"], entry["platforms"]["amd64"])
        with self.assertRaises(ValueError):
            retention.verify_layout(entry, self.layout)


if __name__ == "__main__":
    unittest.main()
