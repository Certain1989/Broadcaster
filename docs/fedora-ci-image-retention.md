<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: CC0-1.0 -->
# Fedora CI image retention

CI uses a single checked-in [image lock](../tools/maintenance/fedora-image-lock.json).
The retained package is `ghcr.io/certain1989/broadcaster-ci-fedora`; runners pull
only the exact approved index digest. The image is a byte-preserving copy of an
official Fedora fixed-release image, not a separately maintained distribution
or build. Fedora signed release/stable package acquisition, OSTree construction,
ABI qualification, guarded Flatpak runtime acquisition, native tests and both
development and production package checks remain unchanged.

## Read-only checks

The shared read-only resolver checks the lock and receipt hashes, all consumer
references, and exact GHCR index/child manifests before a container job can run.
It checks all published architectures, including amd64 and arm64. It never
falls back to Quay or a mutable tag. It does not download the full layers during
resolution: native pulls and full-content publication checks establish layer
availability. The resolver uses the same commit scope as its consumer
(merge-test SHA, or exact PR head for the existing maintenance observations).
A changed lock or resolver is subject to review like any CI code.

The daily monitor reports mirror health and upstream availability separately.
A new upstream Fedora digest does not invalidate the admitted mirror.
Upstream unavailability warrants investigation, but does not stop builds with
a healthy retained image. The monitor continues Fedora lifecycle and existing
OSTree/Flatpak observations. Signed package updating does not freeze the entire
dependency closure, and retaining the base image does not guarantee historical
RPM repository availability or bitwise reproduction.

```sh
python3 tools/maintenance/container_pins.py validate
python3 tools/maintenance/container_pins.py observe --output /tmp/builder-image-observations.json
python3 tools/maintenance/fedora_image_retention.py footprint
```

## Explicit acquisition and qualification

No package-write workflow runs in ordinary PR, fork, scheduled, or release CI.
The publisher is a trusted maintainer-controlled environment using existing
authorized package access, or a reviewed one-time branch-push workflow with
repository checks, exact immutable inputs, a pinned checkout, least-privilege
`contents: read` and `packages: write` in the copy job only. It must not be
triggered by a pull request or execute fork-controlled code. Do not retain a
standing write-capable copy workflow. Do not create credentials or enable paid
billing for this process.

Before copying:

1. Select the fresh official fixed-release index by exact digest. Compare
   independently retrieved official manifest bytes, all child manifests, configs,
   layers and platform identifiers. Authenticate the acquisition through a
   reviewed publisher trust route, record what is and is not cryptographically
   established, and verify Fedora version and signed package provenance.
2. Establish that redistribution, corresponding source and notices are satisfied
   for the actual image. Inventory the exact source packages across architectures,
   retrieve and verify the corresponding source, and establish the compliant,
   durable access mechanism. Availability of a URL alone is neither a source
   receipt nor redistribution clearance. Do not copy outward if this gate fails.
3. Verify GHCR package association, visibility, existing versions, permissions,
   current storage/bandwidth terms and absence of paid dependency. Initial
   visibility/settings changes require the maintainer's explicit approval.
   Check the actual version inventory, not merely the lock. Refuse an unexpected
   version or tag collision and keep the total protected indices bounded.
4. Record the selected digest and all descriptors in the in-flight lock entry.
   Use `candidate` on refresh, or the pending `current` entry for initial
   installation. A pending entry's `publication` is null and cannot be resolved
   for CI as current. Require a reviewed, exact Skopeo version and trust policy.

Run the read-only acquisition check, e.g.:

```sh
python3 tools/maintenance/fedora_image_retention.py acquisition --role candidate
```

Once the above gates are satisfied, copy with the exact source and execution
references from that entry, not a mutable source tag. The retention tag is
derived from the index digest; check that it does not point elsewhere before
publication. These commands illustrate the operation, not approval to publish:

```sh
# Set SOURCE and DESTINATION from the reviewed lock entry; both include @sha256:...
# REVIEWED_SKOPEO_VERSION is the exact recorded "skopeo version X.Y.Z".
set -eu
test "$(skopeo --version)" = "$REVIEWED_SKOPEO_VERSION"
digest=${SOURCE##*@}
test "${DESTINATION##*@}" = "$digest"
test "${DESTINATION%@*}" = ghcr.io/certain1989/broadcaster-ci-fedora
tag="index-${digest#sha256:}"
skopeo copy --all --preserve-digests \
  "docker://$SOURCE" "docker://${DESTINATION%@*}:$tag"
```

Re-read the retained index and every child by digest without credentials. From
an empty, private temporary OCI layout, copy back the retained image anonymously
and verify all object bytes. Preserve the digest or fail; do not convert the
manifest. `--all` includes every platform, and `--preserve-digests` rejects
changes. See [Skopeo copy](https://github.com/podman-container-tools/skopeo/blob/main/docs/skopeo-copy.1.md).

```sh
python3 tools/maintenance/fedora_image_retention.py retained --role candidate
layout=$(mktemp -d)
# Run from a fresh credential-free context; keep the existing TLS/trust policy.
skopeo copy --all --preserve-digests "docker://$DESTINATION" "oci:$layout:verified"
python3 tools/maintenance/fedora_image_retention.py verify-layout --role candidate --layout "$layout"
```

Keep these results and the exact copy tool version in the qualification evidence.
Do not store layer copies as permanent Actions artifacts. For initial installation
use `--role current` in place of `candidate`. Check actual unauthenticated,
native-architecture cold pulls on fresh GitHub-hosted amd64 and arm64 runners and
read-only fork PR access. Verify the selected platform manifest and Fedora release
on each; record the exact jobs. Preserve the old qualified image if possible and
record explicitly if its content or source obligations prevent retention.

The receipt files `docs/ci-image-receipts/<index hex>.json` and
`<index hex>-sources.json` bind the reviewed publication to the immutable index.
The latter records each exact source RPM filename, SHA-256, durable HTTPS URL
and reviewed source disposition. The former records index, origin, acquisition,
execution, UTC verification time, exact copy-tool version, provenance and
redistribution evidence, source inventory digest, and both cold-pull child
digests and CI job URLs. The lock binds both files by SHA-256 and records the corresponding source artifact by immutable GHCR digest. Daily monitoring checks the retained source manifest alongside its image. See
`verify_publication` in `container_pins.py` for the strict schema.
Receipt structure and matching hashes do not replace independent examination
of actual evidence.

## Download corresponding sources

The immutable source artifact for the initial Fedora 45 image is available
anonymously in the same GHCR package. Docker can extract the archive without
starting a container.

```bash
ref=ghcr.io/certain1989/broadcaster-ci-fedora@sha256:eb2a0598934416223d4c91eb644e1348ce854f7469d93080bfb52e777216992f
archive=fedora-45-sources-16145613663a5e031a1c63d18496399a5a3479833d306c039d8f8c337cae66e3.tar
docker pull --platform linux/amd64 "$ref"
container=$(docker create --platform linux/amd64 "$ref" /bin/false)
docker cp "$container:/$archive" "$archive"
docker rm "$container"
printf '%s  %s\n' 01f3609afc7b7bee980ce64cadf35bf9df4626b1e68e4bd9817d12c06b9ffa68 "$archive" | sha256sum --check
```

The archive contains the exact signed source RPMs, the license notices
preserved from the image, and a per-package SHA-256 manifest. The source
distribution follows the retained image. Keep the matching source artifact
available for as long as the image is distributed.

When the initial retention PR is settled, remove the temporary publisher and
cold-pull branches while preserving their run receipts. Remove the retention
branch from the release validation allowlist in a separate follow-up after
its production package validation is complete.

## Promotion, refresh and bounded storage

Review upstream drift and signed package/security monitoring periodically
(monthly), and immediately if a material base-image security issue requires
replacement. Do not refresh solely because Fedora published a new tag. Review
Fedora EOL at least 90 days before expiry and qualify the supported successor
separately. A routine refresh changes the lock and receipts, not every workflow.

- Normally retain the current approved index and one previous qualified index.
  Allow at most one additional in-flight/recovery candidate. Never count unrelated
  packages against this project or accumulate a permanent archive.
- After copy verification, source/provenance admission and cold pulls, prepare
  candidate promotion in a draft PR: new current, former current as rollback,
  candidate cleared. Run all native, development/production Flatpak, OSTree,
  maintenance, EPG, RustSec and REUSE gates with exact candidate inputs and obtain
  independent review before integration.
- Roll back by restoring the prior qualified lock entry through reviewed CI;
  do not use tags or a silent fallback. Retain the former current until the
  replacement qualifies and integration is accepted.
- Before a planned retirement, compare the live package version inventory,
  active branches/runs and protected references. `python3 tools/maintenance/container_pins.py retirement-check --ref "$REF"`
  refuses wrong packages, mutable references and any image or corresponding
  source digest protected by the current, rollback or candidate entry. Passing the exclusion check is **not** deletion authorization. Delete
  only the specific independently checked, owner-approved retired version
  (no automated deletion). Source and provenance receipts remain recoverable.
  Historical commits whose images are intentionally retired need not run forever.

Measure unique layer/config/manifest bytes, including all architectures, and
actual version inventory where available. For perspective, a representative
December 2026 Fedora 45 index contains about 300 MB of unique compressed blobs,
so two similarly sized indices conservatively account for roughly 600 MB before
deduplication, three about 900 MB. These are descriptor estimates, not measured
GHCR billing. Check [GitHub Packages pricing](https://docs.github.com/en/billing/concepts/product-billing/github-packages)
and [container registry permissions](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry)
before publication and periodically thereafter. GHCR retention under project
control avoids upstream garbage collection, but is not an unlimited historical
storage or contractual uptime guarantee.
