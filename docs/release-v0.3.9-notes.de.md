<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.9 — Versionshinweise

Diese Wartungsversion aktualisiert 42 im Lockfile festgelegte Rust-Abhängigkeiten. Funktionen und Oberfläche der Anwendung bleiben unverändert. [Abhängigkeitsupdate](https://github.com/Certain1989/Broadcaster/pull/137)

## Abhängigkeiten

- ammonia, das den HTML-Code in Sendungsbeschreibungen bereinigt, wurde auf 4.2.7 aktualisiert. Diese Version behebt RUSTSEC-2026-0716. Broadcaster lässt die für die Schwachstelle nötigen Tags `math` und `set` nicht zu. v0.3.8 war daher nicht betroffen.
- quick-xml, das XMLTV-Programmführer liest, wurde auf 0.43.0 aktualisiert. Programmführer werden wie bisher verarbeitet.
- Tokio wurde auf 1.55.0 aktualisiert, zbus auf 6.9.0, libc auf 0.2.192 und uuid auf 1.30.0.
- Die indirekten Abhängigkeiten wurden auf die neuesten kompatiblen Versionen aktualisiert, darunter openssl, rustls, hyper-util und rustix.

## Build-Infrastruktur

- Der Flatpak-Build fordert für OSTree genau das geprüfte Fedora-Quellpaket an. Ein neueres Paket in den Fedora-Updates bricht den Build daher nicht mehr ab. Für die Paketierung wird weiterhin OSTree 2026.7 verwendet.
- Die GitHub-Action, die die Release-Dateien hochlädt, wurde auf 3.1.1 aktualisiert.

Diese Änderungen betreffen die Build-Umgebung, nicht die installierte Anwendung. Siehe [Build- und Abhängigkeitswartung (Englisch)](dependency-maintenance.md#native-ci-build-environment).

## Vollständige Rust-Abhängigkeitsupdates

| Crate | Bisher | Neu |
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

Zusätzlich kamen `zocket` 0.2.2 sowie jeweils eine zusätzliche Version von `windows-link` und `windows-sys` (beide 0.101.0) ins Lockfile. `rustc_version`, `semver` und das ältere `core-foundation` 0.9.4 wurden entfernt.

## Aktualisierung

Datenbankformat, stabile App-ID, Flatpak-Berechtigungen und GNOME Platform 51 bleiben unverändert. Das geprüfte eigenständige Flatpak für die passende Architektur im bisherigen Installationsbereich installieren, also mit `--user` oder `--system`. Wer von v0.3.7 oder älter aktualisiert, sollte auch die [Upgrade-Hinweise zu v0.3.8](release-v0.3.8-notes.de.md#aktualisierung) lesen.

Siehe [Installationsanleitung](../README.de.md#broadcaster-installieren), [Release-Verifikation (Englisch)](release-verification.md) und [Versionshinweise zu v0.3.8](release-v0.3.8-notes.de.md).
