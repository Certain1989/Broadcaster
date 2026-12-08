<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.6 — release notes

Maintenance release: security and dependency updates, with a more reliable Flatpak build pipeline. No new application features or changes to the user interface.

- Updated 25 locked Rust dependencies, including serde_json 1.0.157 (RUSTSEC-2026-0649 and RUSTSEC-2026-0650), zbus 6.6.0 and gettext-rs 0.9.0. Replaced the yanked pin-project-lite 0.2.18 with 0.2.19.
- Removed the smart-default dependency in favour of standard Rust defaults; no new application dependencies.
- Updated LuaJIT to revision `b82d612fe6d4d9901e63cb9fb9d7ddd201b03180` (five upstream commits since v0.3.5, in two updates). mpv remains at 0.42.0.
- Reworked CI and release packaging on both x86-64 and AArch64: a shared setup, signed distribution package updates, current Flatpak/OSTree build tools, fresh SDK installations and early prerequisite checks. Existing playback and packaging checks remain enabled.
- Added strict RustSec checks on dependency pull requests; updated the release-upload action from 3.0.3 to 3.0.4.

## Complete Rust dependency updates

| Crate | Previous | Updated |
| --- | --- | --- |
| `ammonia` | 4.2.5 | 4.2.6 |
| `cc` | 1.11.3 | 1.13.0 |
| `crc32fast` | 1.5.5 | 1.5.6 |
| `find-msvc-tools` | 0.1.15 | 0.1.17 |
| `getrandom` | 0.4.3 | 0.4.4 |
| `gettext-rs` | 0.8.0 | 0.9.0 |
| `gettext-sys` | 0.27.0 | 0.27.1 |
| `h2` | 0.4.20 | 0.4.21 |
| `http` | 1.5.0 | 1.6.0 |
| `hyper` | 1.12.0 | 1.13.1 |
| `ipnet` | 2.12.2 | 2.12.3 |
| `memchr` | 2.8.3 | 2.8.4 |
| `pin-project-lite` | 0.2.18 | 0.2.19 |
| `r-efi` | 6.0.0 | 7.2.0 |
| `rustls` | 0.23.46 | 0.23.48 |
| `serde_json` | 1.0.154 | 1.0.157 |
| `signal-hook-registry` | 1.4.8 | 1.4.9 |
| `sync_wrapper` | 1.0.2 | 1.0.3 |
| `toml` | 1.2.2+spec-1.1.0 | 1.2.3+spec-1.1.0 |
| `toml_edit` | 0.25.20+spec-1.1.0 | 0.25.21+spec-1.1.0 |
| `toml_parser` | 1.1.6+spec-1.1.0 | 1.1.7+spec-1.1.0 |
| `zbus` | 6.5.0 | 6.6.0 |
| `zbus_macros` | 6.5.0 | 6.6.0 |
| `zbus_utils` | 6.1.0 | 6.2.0 |
| `zlib-rs` | 0.6.8 | 0.6.9 |

## Upgrading

No database-schema migrations or new Flatpak permissions. Use the existing installation scope and verify the downloaded bundle against the release checksums. GNOME Platform 51 remains the runtime; keep it updated through Flatpak as well.

See the [installation instructions](../README.md#install-broadcaster), [release verification guide](release-verification.md) and [v0.3.5 release notes](release-v0.3.5-notes.md).
