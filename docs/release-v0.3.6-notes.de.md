<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.6 — Versionshinweise

Wartungsversion mit Sicherheits- und Abhängigkeitsupdates sowie einer zuverlässigeren Flatpak-Build-Pipeline. Keine neuen Anwendungsfunktionen oder Änderungen an der Benutzeroberfläche.

- 25 im Lockfile festgelegte Rust-Abhängigkeiten aktualisiert, darunter serde_json 1.0.157 (RUSTSEC-2026-0649 und RUSTSEC-2026-0650), zbus 6.6.0 und gettext-rs 0.9.0. Die zurückgezogene Version 0.2.18 von pin-project-lite wurde durch 0.2.19 ersetzt.
- Die Abhängigkeit smart-default wurde durch Standardimplementierungen in Rust ersetzt. Keine neuen Anwendungsabhängigkeiten.
- LuaJIT auf Revision `b82d612fe6d4d9901e63cb9fb9d7ddd201b03180` aktualisiert (fünf Upstream-Commits seit v0.3.5 in zwei Updates). mpv bleibt bei 0.42.0.
- CI- und Release-Builds für x86-64 und AArch64 überarbeitet: gemeinsame Einrichtung, signierte Distributionspaket-Updates, aktuelle Flatpak-/OSTree-Build-Werkzeuge, frische SDK-Installationen und frühzeitige Prüfung der Voraussetzungen. Die bisherigen Wiedergabe- und Paketprüfungen bleiben aktiv.
- Strenge RustSec-Prüfungen für Pull Requests mit Abhängigkeitsänderungen ergänzt; Release-Upload-Action von 3.0.3 auf 3.0.4 aktualisiert.

## Vollständige Rust-Abhängigkeitsupdates

| Crate | Bisher | Neu |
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

## Aktualisierung

Keine Datenbankschema-Migrationen oder neuen Flatpak-Berechtigungen. Den bisherigen Installationsbereich beibehalten und die Prüfsummen des Releases kontrollieren. GNOME Platform 51 bleibt die Laufzeitumgebung und sollte ebenfalls über Flatpak aktuell gehalten werden.

Siehe [Installationsanleitung](../README.de.md#broadcaster-installieren), [Release-Verifikation (Englisch)](release-verification.md) und [Versionshinweise zu v0.3.5](release-v0.3.5-notes.de.md).
