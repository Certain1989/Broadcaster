<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.7 — release notes

This maintenance release updates ten locked Rust dependencies, including the bundled SQLite engine, and improves the reliability of the Fedora-based CI and Flatpak build pipeline. The application’s features and interface remain the same.

## Dependency and compatibility updates

- Updated the Serde family to 1.0.230, indexmap to 2.15.0, Tokio to 1.54.2, and the tracing packages listed below. [Serde update](https://github.com/Certain1989/Broadcaster/pull/117) · [Rust dependency updates](https://github.com/Certain1989/Broadcaster/pull/123)
- Updated rusqlite to 0.44.0 and libsqlite3-sys to 0.41.0, which bundles SQLite 3.55.0. Duplicate guide and playlist sources retain their existing handling. Compatibility tests cover opening a database from Broadcaster v0.3.1, restoring its backup, and re-exporting the restored data. [SQLite update](https://github.com/Certain1989/Broadcaster/pull/124)

## Build infrastructure and maintenance

- Restored the pinned Flatpak builder and added checks for unavailable images. The build pipeline then moved to Fedora 45 across native tests, RustSec, and Flatpak builds for x86-64 and AArch64. [Builder recovery](https://github.com/Certain1989/Broadcaster/pull/118) · [Fedora migration](https://github.com/Certain1989/Broadcaster/pull/120)
- Development and production Flatpak builds now share verified Fedora packages, Flatpak and OSTree host tooling built and checked for each architecture, and verified Flathub runtime acquisition. The build checks cover host-tool compatibility and sandbox behavior. These changes apply to the build environment. [Build and dependency maintenance](dependency-maintenance.md#native-ci-build-environment) · [Documentation update](https://github.com/Certain1989/Broadcaster/pull/121)
- CI uses one immutable Fedora image retained in the project's GHCR package, with corresponding sources and license notices alongside it. The daily monitor checks the retained image and source manifests separately from upstream availability, so Quay removing an earlier digest no longer interrupts builds using a healthy retained copy. [Image retention and refresh](fedora-ci-image-retention.md) · [Retention change](https://github.com/Certain1989/Broadcaster/pull/125)

## Complete Rust dependency updates

| Crate | Previous | Updated |
| --- | --- | --- |
| `indexmap` | 2.14.2 | 2.15.0 |
| `libsqlite3-sys` | 0.40.0 | 0.41.0 |
| `rusqlite` | 0.43.0 | 0.44.0 |
| `serde` | 1.0.229 | 1.0.230 |
| `serde_core` | 1.0.229 | 1.0.230 |
| `serde_derive` | 1.0.229 | 1.0.230 |
| `tokio` | 1.54.1 | 1.54.2 |
| `tracing` | 0.1.44 | 0.1.45 |
| `tracing-attributes` | 0.1.31 | 0.1.32 |
| `tracing-subscriber` | 0.3.23 | 0.3.24 |

## Upgrading

The release preserves the existing database schema, stable application ID, Flatpak permissions, and GNOME Platform 51 runtime. Install the verified standalone Flatpak for your architecture in the same `--user` or `--system` scope as your existing installation. Keep the GNOME runtime updated through Flatpak.

See the [installation instructions](../README.md#install-broadcaster), [release verification guide](release-verification.md) and [v0.3.6 release notes](release-v0.3.6-notes.md).
