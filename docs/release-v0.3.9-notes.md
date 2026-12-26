<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.9 — release notes

This maintenance release updates 42 locked Rust dependencies. The application’s features and interface remain the same. [Dependency update](https://github.com/Certain1989/Broadcaster/pull/137)

## Dependencies

- Updated ammonia, which cleans the HTML in programme descriptions, to 4.2.7. This version fixes RUSTSEC-2026-0716. Broadcaster does not allow the `math` and `set` tags that the vulnerability requires, so v0.3.8 was not affected.
- Updated quick-xml, which reads XMLTV programme guides, to 0.43.0. Guides are handled as before.
- Updated Tokio to 1.55.0, zbus to 6.9.0, libc to 0.2.192 and uuid to 1.30.0.
- Updated the indirect dependencies to their latest compatible versions, including openssl, rustls, hyper-util and rustix.

## Build infrastructure

- The Flatpak build requests the exact reviewed Fedora source package for OSTree, so a newer package in Fedora's updates no longer stops the build. The OSTree version used for packaging remains 2026.7.
- Updated the GitHub action that uploads the release files to 3.1.1.

These changes apply to the build environment, not to the installed application. See [build and dependency maintenance](dependency-maintenance.md#native-ci-build-environment).

## Complete Rust dependency updates

| Crate | Previous | Updated |
| --- | --- | --- |
| `ammonia` | 4.2.6 | 4.2.7 |
| `async-trait` | 0.1.92 | 0.1.95 |
| `autocfg` | 1.5.1 | 1.5.2 |
| `cc` | 1.13.0 | 1.16.0 |
| `field-offset` | 0.3.6 | 0.3.7 |
| `find-msvc-tools` | 0.1.17 | 0.1.18 |
| `hyper-rustls` | 0.27.10 | 0.27.11 |
| `hyper-util` | 0.1.21 | 0.1.22 |
| `js-sys` | 0.3.107 | 0.3.108 |
| `libc` | 0.2.191 | 0.2.192 |
| `mio` | 1.2.5 | 1.2.6 |
| `openssl` | 0.10.82 | 0.10.83 |
| `openssl-macros` | 0.1.1 | 0.1.2 |
| `openssl-sys` | 0.9.118 | 0.9.119 |
| `ordered-stream` | 0.2.0 | 0.2.1 |
| `proc-macro2` | 1.0.107 | 1.0.112 |
| `quick-xml` | 0.42.0 | 0.43.0 |
| `rustix` | 1.1.6 | 1.1.7 |
| `rustls` | 0.23.48 | 0.23.49 |
| `schannel` | 0.1.30 | 0.1.31 |
| `siphasher` | 1.0.4 | 1.0.6 |
| `smallvec` | 1.16.6 | 1.16.7 |
| `socket2` | 0.6.5 | 0.6.7 |
| `system-configuration` | 0.7.0 | 0.8.0 |
| `tokio` | 1.54.2 | 1.55.0 |
| `toml_edit` | 0.25.21+spec-1.1.0 | 0.25.22+spec-1.1.0 |
| `tracing-core` | 0.1.36 | 0.1.37 |
| `uuid` | 1.29.3 | 1.30.0 |
| `version-compare` | 0.2.1 | 0.2.2 |
| `wasm-bindgen` | 0.2.130 | 0.2.131 |
| `wasm-bindgen-futures` | 0.4.80 | 0.4.81 |
| `wasm-bindgen-macro` | 0.2.130 | 0.2.131 |
| `wasm-bindgen-macro-support` | 0.2.130 | 0.2.131 |
| `wasm-bindgen-shared` | 0.2.130 | 0.2.131 |
| `web-sys` | 0.3.107 | 0.3.108 |
| `windows-registry` | 0.6.1 | 0.101.0 |
| `windows-result` | 0.4.1 | 0.101.0 |
| `windows-strings` | 0.5.1 | 0.101.0 |
| `zbus` | 6.6.0 | 6.9.0 |
| `zbus_macros` | 6.6.0 | 6.9.0 |
| `zlib-rs` | 0.6.9 | 0.6.10 |
| `zruntime` | 0.2.4 | 0.2.5 |

In addition, `zocket` 0.2.2 and additional versions of `windows-link` and `windows-sys` (both 0.101.0) were added to the lockfile. `rustc_version`, `semver` and the older `core-foundation` 0.9.4 were removed.

## Upgrading

The database format, stable application ID, Flatpak permissions and GNOME Platform 51 runtime are unchanged. Install the verified standalone Flatpak for your architecture in the same `--user` or `--system` scope as your existing installation. If you are upgrading from v0.3.7 or earlier, also read the [upgrade notes for v0.3.8](release-v0.3.8-notes.md#upgrading).

See the [installation instructions](../README.md#install-broadcaster), [release verification guide](release-verification.md) and [v0.3.8 release notes](release-v0.3.8-notes.md).
