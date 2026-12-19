# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reproduce the reviewed source artifact using only pinned inputs."""
from concurrent.futures import ThreadPoolExecutor
from hashlib import file_digest, sha256
from io import BytesIO
from pathlib import Path, PurePosixPath
import gzip
import json
import subprocess
import sys
import tarfile

INDEX = "16145613663a5e031a1c63d18496399a5a3479833d306c039d8f8c337cae66e3"
ARCHIVE_HASH = "01f3609afc7b7bee980ce64cadf35bf9df4626b1e68e4bd9817d12c06b9ffa68"
MANIFEST_HASH = "eb2a0598934416223d4c91eb644e1348ce854f7469d93080bfb52e777216992f"
CONFIG_TYPE = "application/vnd.oci.image.config.v1+json"
MANIFEST_TYPE = "application/vnd.oci.image.manifest.v1+json"


def hash_file(path):
    with path.open("rb") as stream:
        return file_digest(stream, "sha256").hexdigest()


def verify(path, expected):
    if hash_file(path) != expected:
        raise ValueError(f"SHA-256 mismatch: {path.name}")


def download_source(directory, source):
    filename = source["filename"]
    if Path(filename).name != filename or not filename.endswith(".src.rpm"):
        raise ValueError(f"Invalid source filename: {filename}")
    name, version, release = filename.removesuffix(".src.rpm").rsplit("-", 2)
    url = f"https://kojipkgs.fedoraproject.org/packages/{name}/{version}/{release}/data/signed/f577861e/src/{filename}"
    if source["url"] != url:
        raise ValueError(f"Unexpected URL: {filename}")
    path = directory / filename
    if not path.exists():
        subprocess.run(["curl", "--fail", "--silent", "--show-error", "--location",
                        "--proto", "=https", "--proto-redir", "=https",
                        "--retry", "2", "--max-time", "180", "--output", str(path), url],
                       check=True)
    verify(path, source["sha256"])
    if path.stat().st_size != source["bytes"]:
        raise ValueError(f"Size mismatch: {filename}")


def add_entry(archive, name, size, data):
    item = tarfile.TarInfo(name)
    item.size = size
    item.mode = 0o644
    archive.addfile(item, data)


def reproduce_archive(directory, evidence_bytes, sources):
    srpms = directory / "srpms"
    srpms.mkdir(exist_ok=True)
    with ThreadPoolExecutor(max_workers=6) as pool:
        list(pool.map(lambda source: download_source(srpms, source), sources))
    blobs = directory / "image/blobs/sha256"
    index = json.loads((blobs / INDEX).read_bytes())
    path = directory / f"fedora-45-sources-{INDEX}.tar"
    with tarfile.open(path, "w") as archive:
        add_entry(archive, "verified-sources.json", len(evidence_bytes), BytesIO(evidence_bytes))
        for source in sources:
            filename = source["filename"]
            with (srpms / filename).open("rb") as data:
                add_entry(archive, f"srpms/{filename}", source["bytes"], data)
        for descriptor in index["manifests"]:
            arch = descriptor["platform"]["architecture"]
            manifest = json.loads((blobs / descriptor["digest"].split(":")[1]).read_bytes())
            for layer in manifest["layers"]:
                with tarfile.open(blobs / layer["digest"].split(":")[1], "r|*") as image:
                    for member in image:
                        name = member.name.removeprefix("./")
                        if member.isfile() and name.startswith("usr/share/licenses/"):
                            if ".." in PurePosixPath(name).parts:
                                raise ValueError(f"Invalid notice path: {name}")
                            with image.extractfile(member) as data:
                                add_entry(archive, f"notices/{arch}/{name}", member.size, data)
    verify(path, ARCHIVE_HASH)
    return path


def source_layout(directory, archive, evidence_bytes):
    layout = directory / "source"
    blobs = layout / "blobs/sha256"
    blobs.mkdir(parents=True, exist_ok=True)

    def json_blob(media_type, content):
        data = json.dumps(content, sort_keys=True, separators=(",", ":")).encode()
        digest = sha256(data).hexdigest()
        (blobs / digest).write_bytes(data)
        return {"mediaType": media_type, "digest": "sha256:" + digest, "size": len(data)}

    pending = layout / "layer.tar.gz"
    with pending.open("wb") as stream:
        with gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0, compresslevel=1) as zipped:
            with tarfile.open(fileobj=zipped, mode="w|") as layer:
                with archive.open("rb") as data:
                    add_entry(layer, archive.name, archive.stat().st_size, data)
                add_entry(layer, "verified-sources.json", len(evidence_bytes), BytesIO(evidence_bytes))
    layer_hash = hash_file(pending)
    with gzip.open(pending, "rb") as stream:
        diff_id = file_digest(stream, "sha256").hexdigest()
    layer = {"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
             "digest": "sha256:" + layer_hash, "size": pending.stat().st_size}
    pending.replace(blobs / layer_hash)
    config = json_blob(CONFIG_TYPE, {
        "architecture": "amd64", "os": "linux",
        "rootfs": {"type": "layers", "diff_ids": ["sha256:" + diff_id]},
        "config": {"Labels": {
            "org.opencontainers.image.title": "Fedora 45 corresponding sources",
            "org.opencontainers.image.description": "Source RPMs and notices for sha256:" + INDEX,
            "org.opencontainers.image.source": "https://github.com/Certain1989/Broadcaster",
        }},
    })
    manifest = json_blob(MANIFEST_TYPE, {
        "schemaVersion": 2, "mediaType": MANIFEST_TYPE, "config": config, "layers": [layer],
    })
    if manifest["digest"] != "sha256:" + MANIFEST_HASH:
        raise ValueError("Source OCI manifest did not reproduce the reviewed digest")
    manifest["annotations"] = {"org.opencontainers.image.ref.name": "source"}
    (layout / "index.json").write_text(json.dumps({"schemaVersion": 2, "manifests": [manifest]}) + "\n")
    (layout / "oci-layout").write_text('{"imageLayoutVersion":"1.0.0"}\n')
    print(manifest["digest"])


def main():
    directory = Path(sys.argv[1]).resolve()
    evidence_bytes = Path(__file__).with_name("verified-sources.json").read_bytes()
    evidence = json.loads(evidence_bytes)
    sources = evidence["source_rpms"]
    if evidence["image_index"] != "sha256:" + INDEX or len(sources) != 109:
        raise ValueError("Unexpected source evidence")
    source_layout(directory, reproduce_archive(directory, evidence_bytes, sources), evidence_bytes)


if __name__ == "__main__":
    main()
