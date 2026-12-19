<!--
SPDX-FileCopyrightText: 2026 Broadcaster contributors
SPDX-License-Identifier: CC0-1.0
-->

# Initial Fedora CI image publication

This branch is for the initial GHCR upload. Keep the publisher workflow out of
the retention PR and the default branch. The first push that creates
`maintenance/publish-fedora-image-once` triggers the job. Later pushes and
GitHub Actions reruns cannot start the publisher.

The runner reconstructs the source archive from 109 verified source RPMs and
the license files in the exact Fedora image. The source manifest records the
signed RPM digests and the Fedora signing key fingerprint. The job checks the
archive hash and both OCI digests before obtaining registry credentials in
the publication step. It publishes the sources before the image and refuses
to overwrite a conflicting tag.

The destination is `ghcr.io/certain1989/broadcaster-ci-fedora`. For the Fedora
index digest without its `sha256:` prefix, the two tags start with `sources-`
and `index-`. The source OCI artifact contains the source tar archive and
the verification manifest. Those files can be extracted from its image
filesystem without running it.

Review the source distribution and workflow before the push. GitHub package
visibility, anonymous readback, both native cold pulls, and CI admission are
separate steps after upload. Inspect any partial upload before preparing a
new reviewed publication attempt.
