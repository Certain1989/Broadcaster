# SPDX-FileCopyrightText: 2026 Broadcaster contributors
# SPDX-License-Identifier: GPL-3.0-or-later
"""Resolve one reviewed Fedora CI image; observe upstream independently of its retained copy."""
import argparse
import datetime as dt
import hashlib
import json
import re
import sys
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path

FEDORA = "quay.io/fedora/fedora:45"
ORIGIN = "quay.io/fedora/fedora"
ACQUISITION = {ORIGIN, "registry.fedoraproject.org/fedora"}
MIRROR = "ghcr.io/certain1989/broadcaster-ci-fedora"
LOCK = Path("tools/maintenance/fedora-image-lock.json")
RECEIPTS = Path("docs/ci-image-receipts")
FEDORA_EOL = dt.date(2027, 12, 8)
NATIVE = {"ci-fast.yaml": ("fast",),
          "ci.yaml": ("rust", "native-guide_mapping", "native-integrated"),
          "release.yaml": ("source-check",),
          "epg-capacity.yaml": ("importer-capacity",),
          "rustsec-weekly.yml": ("rustsec",)}
PACKAGING = ("ci.yaml", "release.yaml")
OSTREE = {"ostree-ci.yml": ("fedora", "abi"), "container-pins.yml": ("ostree",)}
DIGEST = re.compile(r"sha256:[0-9a-f]{64}")
REQUIRED = {"amd64", "arm64"}
INDEX_TYPES = {"application/vnd.oci.image.index.v1+json",
               "application/vnd.docker.distribution.manifest.list.v2+json"}
MANIFEST_TYPES = {"application/vnd.oci.image.manifest.v1+json",
                  "application/vnd.docker.distribution.manifest.v2+json"}
IMAGE_EXPRESSION = "${{ needs.fedora-image.outputs.image }}"
RESOLVER_WORKFLOW = "./.github/workflows/fedora-image.yml"
MAX_JSON = 1024 * 1024


def require(condition, message):
    if not condition:
        raise ValueError(message)


def valid_digest(digest):
    return isinstance(digest, str) and DIGEST.fullmatch(digest) is not None


def sha256(data):
    return "sha256:" + hashlib.sha256(data).hexdigest()


def reject_duplicate_keys(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result, "Duplicate JSON key")
        result[key] = value
    return result


def decode_json(data):
    require(len(data) <= MAX_JSON, "Oversize JSON")
    return json.loads(data, object_pairs_hook=reject_duplicate_keys)


def exact_keys(obj, keys, context):
    require(isinstance(obj, dict) and set(obj) == set(keys), f"Invalid {context} fields")


def descriptor(value):
    exact_keys(value, ("digest", "size"), "descriptor")
    require(valid_digest(value["digest"]) and type(value["size"]) is int
            and 0 < value["size"] <= 2**31, "Invalid descriptor digest/size")
    return value


def descriptor_from_registry(obj):
    require(isinstance(obj, dict), "Invalid descriptor object")
    return descriptor({"digest": obj.get("digest"), "size": obj.get("size")})


def parse_date(value):
    require(isinstance(value, str) and re.fullmatch(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z", value),
            "Invalid UTC publication timestamp")
    return dt.datetime.fromisoformat(value.replace("Z", "+00:00"))


def receipt_path(root, index, suffix):
    return root / RECEIPTS / (index.removeprefix("sha256:") + suffix)


def checked_file(path, digest):
    require(valid_digest(digest), "Missing receipt digest")
    require(path.is_file() and not path.is_symlink(), "Missing/invalid publication receipt")
    raw = path.read_bytes()
    require(sha256(raw) == digest, "Publication receipt hash mismatch")
    return decode_json(raw)


def verify_publication(root, entry):
    # These are reviewed evidence references, not signatures or automatic legal
    # clearance. Admission requires the actual receipts and native cold pulls.
    publication = entry["publication"]
    exact_keys(publication, ("verified_at", "receipt", "sources", "source_artifact"), "publication")
    parse_date(publication["verified_at"])
    index = entry["index"]
    artifact = publication["source_artifact"]
    require(isinstance(artifact, str) and artifact.startswith(MIRROR + "@")
            and valid_digest(artifact.removeprefix(MIRROR + "@")) and artifact != entry["execution"],
            "Invalid retained source artifact reference")
    receipt = checked_file(receipt_path(root, index, ".json"), publication["receipt"])
    exact_keys(receipt, ("index", "origin", "acquisition", "execution", "verified_at", "copy_tool",
                         "provenance", "redistribution", "sources", "source_artifact", "cold_pulls"), "receipt")
    for key in ("index", "origin", "acquisition", "execution"):
        require(receipt[key] == entry[key], f"Receipt {key} mismatch")
    require(receipt["verified_at"] == publication["verified_at"] and receipt["sources"] == publication["sources"],
            "Receipt timestamp/source mismatch")
    require(receipt["source_artifact"] == artifact, "Receipt source artifact mismatch")
    for key in ("copy_tool", "provenance", "redistribution"):
        require(isinstance(receipt[key], str) and 1 <= len(receipt[key].strip()) <= 2000,
                "Missing reviewable publication evidence")
    require(re.fullmatch(r"skopeo version \d+\.\d+\.\d+(?:[-+][\w.-]+)?", receipt["copy_tool"]),
            "Copy tool version is not pinned")
    exact_keys(receipt["cold_pulls"], REQUIRED, "cold pulls")
    for arch, proof in receipt["cold_pulls"].items():
        exact_keys(proof, ("child", "run"), "cold pull receipt")
        require(proof["child"] == entry["platforms"][arch]["manifest"]
                and isinstance(proof["run"], str)
                and re.fullmatch(r"https://github\.com/Certain1989/Broadcaster/actions/runs/[0-9]+(?:/job/[0-9]+)?", proof["run"]),
                "Missing native cold-pull evidence")
    sources = checked_file(receipt_path(root, index, "-sources.json"), publication["sources"])
    exact_keys(sources, ("index", "distribution", "packages"), "source inventory")
    require(sources["index"] == index and isinstance(sources["distribution"], str)
            and 1 <= len(sources["distribution"].strip()) <= 2000, "Source disposition missing")
    require(isinstance(sources["packages"], list) and sources["packages"], "Source inventory empty")
    seen = set()
    for package in sources["packages"]:
        exact_keys(package, ("filename", "sha256", "url"), "source package")
        name, url = package["filename"], package["url"]
        require(isinstance(name, str) and re.fullmatch(r"[A-Za-z0-9_+.-]+\.src\.rpm", name)
                and name not in seen and valid_digest(package["sha256"]), "Invalid source package")
        require(isinstance(url, str) and url.startswith("https://")
                and not any(char in url for char in "\r\n\t ") and len(url) <= 1000,
                "Invalid exact source URL")
        seen.add(name)


def validate_entry(root, entry, *, qualified):
    exact_keys(entry, ("index", "origin", "acquisition", "execution", "platforms", "publication"), "image")
    index = entry["index"]
    require(valid_digest(index), "Invalid locked index")
    require(entry["origin"] == f"{ORIGIN}@{index}", "Invalid upstream index/repository")
    require(entry["acquisition"] in {f"{repo}@{index}" for repo in ACQUISITION}, "Invalid official acquisition source")
    require(entry["execution"] == f"{MIRROR}@{index}", "Invalid retained index/repository")
    platforms = entry["platforms"]
    require(isinstance(platforms, dict) and REQUIRED <= set(platforms) and len(platforms) <= 16,
            "Required architecture missing")
    manifests = set()
    blobs = {}
    for arch, value in platforms.items():
        require(re.fullmatch(r"[a-z0-9_]+", arch) is not None, "Invalid architecture")
        exact_keys(value, ("manifest", "size", "config", "layers"), "platform")
        desc = descriptor({"digest": value["manifest"], "size": value["size"]})
        require(desc["digest"] not in manifests, "Duplicate child manifest")
        manifests.add(desc["digest"])
        require(isinstance(value["layers"], list) and 1 <= len(value["layers"]) <= 64,
                "Invalid layers")
        for blob in [descriptor(value["config"]), *(descriptor(x) for x in value["layers"])]:
            previous = blobs.setdefault(blob["digest"], blob["size"])
            require(previous == blob["size"], "Conflicting blob sizes")
    if entry["publication"] is not None:
        verify_publication(root, entry)
    else:
        require(not qualified, "Image has no reviewed publication evidence")
    return entry


def read_lock(root, *, qualified=True):
    path = root / LOCK
    require(path.is_file() and not path.is_symlink(), "Missing or invalid image lock")
    lock = decode_json(path.read_bytes())
    exact_keys(lock, ("schema_version", "release", "current", "rollback", "candidate"), "lock")
    require(type(lock["schema_version"]) is int and lock["schema_version"] == 1
            and type(lock["release"]) is int and lock["release"] == 45, "Unsupported lock/release")
    validate_entry(root, lock["current"], qualified=qualified)
    indices = {lock["current"]["index"]}
    for key in ("rollback", "candidate"):
        if lock[key] is not None:
            validate_entry(root, lock[key], qualified=(key == "rollback"))
            require(lock[key]["index"] not in indices, "Duplicate retained index")
            indices.add(lock[key]["index"])
    return lock


def retained_refs(lock):
    refs = set()
    for role in ("current", "rollback", "candidate"):
        entry = lock[role]
        if entry is not None:
            refs.add(entry["execution"])
            if entry["publication"] is not None:
                refs.add(entry["publication"]["source_artifact"])
    return refs


def retirement_check(lock, ref):
    require(isinstance(ref, str) and re.fullmatch(re.escape(MIRROR) + "@" + DIGEST.pattern, ref),
            "Wrong package or mutable/invalid retirement reference")
    require(ref not in retained_refs(lock), "Current, rollback or in-flight candidate cannot be retired")
    # This is only an exclusion check. Never performs or approves deletion.


def job_sections(source):
    # CI definitions deliberately use literal two-space job keys. Count all
    # container/image mappings below and reject unexpected/reformatted ones.
    require(source.count("\njobs:\n") == 1 or source.startswith("jobs:\n"), "Missing/duplicate jobs mapping")
    body = source.split("jobs:\n", 1)[1]
    sections = re.findall(r"^  ([A-Za-z0-9_-]+):[ \t]*\n(.*?)(?=^  \S|\Z)", body, re.M | re.S)
    require(len(sections) == len(dict(sections)), "Duplicate workflow job")
    return dict(sections)


def all_consumers():
    result = {path: set(jobs) for path, jobs in NATIVE.items()}
    for path in PACKAGING:
        result[path].add("flatpak")
    for path, jobs in OSTREE.items():
        result.setdefault(path, set()).update(jobs)
    return result


def validate_workflows(root):
    workflows = root / ".github/workflows"
    expected = all_consumers()
    resolver = (workflows / "fedora-image.yml").read_text(encoding="utf-8")
    # The resolver's ordinary and exact-PR-head paths are fixed and read-only.
    for literal in ("  workflow_call:", "      checkout-pr-head:", "        type: boolean",
                    "        default: false", "  contents: read", "  resolve:",
                    "      image: ${{ steps.pin.outputs.image }}", "persist-credentials: false",
                    "ref: ${{ inputs.checkout-pr-head && github.event.pull_request.head.sha || github.sha }}",
                    "image=$(python3 tools/maintenance/container_pins.py resolve)"):
        require(literal in resolver, "Resolver definition changed: " + literal)
    require(not re.search(r"\b(?:packages|contents|issues|pull-requests|id-token):\s*write\b", resolver),
            "Resolver unexpectedly write-capable")
    for file in sorted(workflows.glob("*.y*ml")):
        name = file.name
        source = file.read_text(encoding="utf-8")
        if name not in expected:
            if name != "fedora-image.yml":
                require(not (MIRROR in source or ORIGIN in source or IMAGE_EXPRESSION in source
                             or re.search(r"^\s*container\s*:", source, re.M)),
                        "Unexpected image consumer: " + name)
            continue
        jobs = job_sections(source)
        require("fedora-image" in jobs, "Missing image resolver: " + name)
        resolve = jobs["fedora-image"]
        required_resolver = f"    uses: {RESOLVER_WORKFLOW}\n    permissions:\n      contents: read\n"
        if name == "release.yaml":
            release_guard = (
                "    if: github.repository == 'Certain1989/Broadcaster' && "
                "((github.event_name == 'push' && github.ref_type == 'tag') || "
                "(github.event_name == 'pull_request' && (startsWith(github.head_ref, 'release/') || "
                "github.head_ref == 'maintenance/refresh-flatpak-builder' || "
                "github.head_ref == 'maintenance/fedora-image-retention') && "
                "github.event.pull_request.head.repo.full_name == github.repository))\n"
            )
            required_resolver = release_guard + required_resolver
        if name in ("rustsec-weekly.yml", "container-pins.yml"):
            required_resolver += "    with:\n      checkout-pr-head: true\n"
        require(resolve == required_resolver, "Invalid resolver call/override: " + name)
        for job in expected[name]:
            require(job in jobs, "Missing image consumer: " + name + "/" + job)
            section = jobs[job]
            blocks = re.findall(r"^    container:[ \t]*\n(.*?)(?=^    \S|\Z)", section, re.M | re.S)
            require(len(blocks) == 1 and len(re.findall(r"^    container:", section, re.M)) == 1,
                    "Missing/nonliteral container: " + name + "/" + job)
            require(re.findall(r"^      image: (.*)$", blocks[0], re.M) == [IMAGE_EXPRESSION],
                    "Container bypass: " + name + "/" + job)
            dependencies = re.findall(r"^    needs: (.*)$", section, re.M)
            require(len(dependencies) == 1, "Missing/duplicate resolver dependency")
            required_needs = {("ci.yaml", "flatpak"): "[fedora-image, ostree]",
                              ("release.yaml", "flatpak"): "[fedora-image, source-check, reuse, ostree]",
                              ("ostree-ci.yml", "fedora"): "[fedora-image, source]",
                              ("ostree-ci.yml", "abi"): "[fedora-image, fedora]"}
            require(dependencies[0] == required_needs.get((name, job), "fedora-image"),
                    "Resolver or same-run producer dependency changed")
            # Always()/failure()/cancelled() can bypass failed dependencies.
            conditions = re.findall(r"^    if: (.*)$", section, re.M)
            require(len(conditions) <= 1, "Duplicate consumer condition")
            for condition in conditions:
                require(not condition.startswith(("|", ">"))
                        and not re.search(r"\b(?:always|failure|cancelled)\s*\(", condition),
                        "Consumer can bypass failed resolver")
        require(len(re.findall(r"^\s*container\s*:", source, re.M)) == len(expected[name])
                and len(re.findall(r"^\s*image\s*:", source, re.M)) == len(expected[name]),
                "Unexpected image/container mapping: " + name)
        require(ORIGIN not in source and MIRROR not in source, "Literal execution reference: " + name)
    require(all((workflows / path).is_file() for path in expected), "Missing consumer workflow")
    # Reusable producer and both packagers must use the exact same merge-test
    # resolver semantics; their same-run artifact dependencies remain intact.
    for name in PACKAGING:
        section = job_sections((workflows / name).read_text())["ostree"]
        require("    uses: ./.github/workflows/ostree-ci.yml\n" in section
                and "with:" not in section, "Unexpected reusable OSTree override")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


class Registry:
    """Anonymous exact-manifest reads; no registry/user credentials are inherited."""
    def __init__(self):
        self.opener = urllib.request.build_opener(NoRedirect())
        self.token = None

    def read(self, url, headers):
        with self.opener.open(urllib.request.Request(url, headers=headers), timeout=15) as result:
            require(result.status == 200, "Unexpected registry response")
            data = result.read(MAX_JSON + 1)
            require(len(data) <= MAX_JSON, "Oversize registry object")
            return data, result.headers

    def __call__(self, repository, ref):
        require(repository in ACQUISITION | {MIRROR}, "Unexpected registry")
        require(valid_digest(ref) or (repository == ORIGIN and ref == "45"), "Invalid registry reference")
        host, path = repository.split("/", 1)
        headers = {"Accept": ", ".join(sorted(INDEX_TYPES | MANIFEST_TYPES))}
        if repository == MIRROR:
            if self.token is None:
                query = urllib.parse.urlencode({"service": "ghcr.io", "scope": "repository:" + path + ":pull"})
                raw, _ = self.read("https://ghcr.io/token?" + query, {"Accept": "application/json"})
                token_document = decode_json(raw)
                require(isinstance(token_document, dict), "Invalid anonymous token response")
                self.token = token_document.get("token")
                require(isinstance(self.token, str) and 0 < len(self.token) <= 8192
                        and not any(c.isspace() for c in self.token), "Invalid anonymous pull token")
            headers["Authorization"] = "Bearer " + self.token
        raw, response = self.read(f"https://{host}/v2/{path}/manifests/{ref}", headers)
        digest = sha256(raw)
        require(response.get("Docker-Content-Digest") in (None, digest), "Registry digest header mismatch")
        require(not valid_digest(ref) or digest == ref, "Returned manifest bytes have wrong digest")
        return digest, len(raw), decode_json(raw)


def read_index(repository, ref, lookup):
    digest, _, obj = lookup(repository, ref)
    require(valid_digest(digest) and (not valid_digest(ref) or digest == ref), "Unexpected index digest")
    require(isinstance(obj, dict) and obj.get("schemaVersion") == 2 and obj.get("mediaType") in INDEX_TYPES,
            "Expected multi-platform index")
    require(isinstance(obj.get("manifests"), list) and 1 <= len(obj["manifests"]) <= 16, "Invalid index descriptors")
    platforms, manifests = {}, set()
    for item in obj["manifests"]:
        desc = descriptor_from_registry(item)
        require(item.get("mediaType") in MANIFEST_TYPES, "Unexpected child media type")
        platform = item.get("platform")
        require(isinstance(platform, dict) and platform.get("os") == "linux"
                and isinstance(platform.get("architecture"), str)
                and re.fullmatch(r"[a-z0-9_]+", platform["architecture"]), "Invalid platform")
        arch = platform["architecture"]
        require(arch not in platforms and desc["digest"] not in manifests, "Duplicate platform/child")
        manifests.add(desc["digest"])
        child_digest, child_size, child = lookup(repository, desc["digest"])
        require(isinstance(child, dict) and child_digest == desc["digest"] and child_size == desc["size"]
                and child.get("mediaType") == item["mediaType"] and child.get("schemaVersion") == 2,
                "Invalid or unavailable child manifest: " + arch)
        require(isinstance(child.get("layers"), list) and 1 <= len(child["layers"]) <= 64,
                "Invalid layer descriptors")
        platforms[arch] = {"manifest": desc["digest"], "size": desc["size"],
                           "config": descriptor_from_registry(child.get("config")),
                           "layers": [descriptor_from_registry(x) for x in child["layers"]]}
    require(REQUIRED <= set(platforms), "Index lacks required architectures")
    return digest, platforms


def verify_retained(entry, lookup):
    digest, platforms = read_index(MIRROR, entry["index"], lookup)
    require(digest == entry["index"] and platforms == entry["platforms"], "Retained content differs from lock")
    return entry["execution"]


def verify_retained_source(entry, lookup):
    ref = entry["publication"]["source_artifact"]
    expected = ref.removeprefix(MIRROR + "@")
    digest, _, manifest = lookup(MIRROR, expected)
    require(digest == expected and isinstance(manifest, dict)
            and manifest.get("schemaVersion") == 2 and manifest.get("mediaType") in MANIFEST_TYPES,
            "Retained source artifact differs from lock")
    descriptor_from_registry(manifest.get("config"))
    layers = manifest.get("layers")
    require(isinstance(layers, list) and 1 <= len(layers) <= 64,
            "Invalid retained source artifact layers")
    for layer in layers:
        descriptor_from_registry(layer)


def resolve(root, lookup=None):
    lock = read_lock(root)
    validate_workflows(root)
    return verify_retained(lock["current"], lookup or Registry())


def shared_pins(root):
    lock = read_lock(root)
    validate_workflows(root)
    return [lock["current"]["execution"]]


def lifecycle(today=None):
    remaining = (FEDORA_EOL - (today or dt.datetime.now(dt.timezone.utc).date())).days
    print(f"Fedora 45 scheduled EOL: {FEDORA_EOL}; {remaining} days remaining")
    if remaining <= 90:
        print("Qualify a supported successor before EOL; no automatic migration.")
        return 1
    return 0


def observation(key, title, fail, detail):
    return {"key": key, "title": title, "status": "fail" if fail else "pass", "kind": "ci", "detail": detail}


def check(root, lookup=None):
    # Failure of upstream discovery is an actionable maintenance result, not a
    # reason to invalidate a verified and retained build input.
    lookup = lookup or Registry()
    results = []
    failed = bool(lifecycle())
    try:
        lock = read_lock(root)
        validate_workflows(root)
        for role in ("current", "rollback", "candidate"):
            entry = lock[role]
            if entry is not None and (role != "candidate" or entry["publication"] is not None):
                verify_retained(entry, lookup)
                verify_retained_source(entry, lookup)
                print(f"Retained {role} image and source manifests match lock: {entry['execution']}")
        results.append(observation("flatpak-builder-image", "CI builder image or lifecycle check failed", failed,
                                   "Retained image, corresponding source and lifecycle check; no automatic pin change."))
    except (OSError, ValueError, TypeError, KeyError) as exc:
        failed = True
        results.append(observation("flatpak-builder-image", "CI builder image or lifecycle check failed", True,
                                   "Retained lock/registry validation failed; inspect run."))
        print("Retained image check failed:", type(exc).__name__)
    try:
        latest, _ = read_index(ORIGIN, "45", lookup)
        print("Current official candidate:", ORIGIN + "@" + latest)
        results.append(observation("fedora-upstream-image", "Official Fedora image observation unavailable", False,
                                   "Current official index is available; drift does not promote or invalidate a retained image."))
    except (OSError, ValueError, TypeError, KeyError) as exc:
        print("Official candidate lookup failed:", type(exc).__name__)
        results.append(observation("fedora-upstream-image", "Official Fedora image observation unavailable", True,
                                   "Review official acquisition route; retained CI image is checked separately."))
    return int(failed), results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("resolve", "validate", "observe", "retirement-check"))
    parser.add_argument("--output", type=Path)
    parser.add_argument("--ref")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    try:
        if args.command == "resolve":
            print(resolve(root))
        elif args.command == "validate":
            print(shared_pins(root))
        elif args.command == "retirement-check":
            retirement_check(read_lock(root), args.ref)
            print("Reference is not protected by lock; separate reviewed deletion authorization still required.")
        else:
            status, results = check(root)
            require(args.output is not None, "Missing observation output")
            args.output.write_text(json.dumps(results, indent=2) + "\n", encoding="utf-8")
            for result in results:
                print(result["key"], result["status"], result["detail"])
            return status
        return 0
    except (OSError, ValueError, TypeError, KeyError) as exc:
        # Avoid dumping network exception bodies or bearer credentials.
        print("Container image validation failed:", type(exc).__name__,
              str(exc) if isinstance(exc, ValueError) else "", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
