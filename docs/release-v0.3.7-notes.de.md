<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.7 — Versionshinweise

Diese Wartungsversion aktualisiert zehn im Lockfile festgelegte Rust-Abhängigkeiten, darunter die mitgelieferte SQLite-Version. Sie verbessert außerdem die Zuverlässigkeit der Fedora-basierten CI und der Flatpak-Builds. Funktionen und Oberfläche der Anwendung bleiben unverändert.

## Abhängigkeiten und Kompatibilität

- Serde und die zugehörigen Crates wurden auf 1.0.230 aktualisiert, indexmap auf 2.15.0 und Tokio auf 1.54.2. Die neuen Versionen der tracing-Pakete stehen in der Tabelle unten. [Serde-Update](https://github.com/Certain1989/Broadcaster/pull/117) · [Rust-Abhängigkeitsupdates](https://github.com/Certain1989/Broadcaster/pull/123)
- rusqlite 0.44.0 und libsqlite3-sys 0.41.0 bringen SQLite 3.55.0 mit. Doppelte Programmquellen und Wiedergabelisten werden weiterhin wie bisher behandelt. Die Kompatibilitätstests prüfen das Öffnen einer Datenbank aus Broadcaster v0.3.1, das Wiederherstellen ihrer Sicherung und den erneuten Export der wiederhergestellten Daten. [SQLite-Update](https://github.com/Certain1989/Broadcaster/pull/124)

## Build-Infrastruktur und Wartung

- Das festgelegte Flatpak-Builder-Image wurde zunächst wiederhergestellt und um Prüfungen auf nicht verfügbare Images ergänzt. Danach wurde die Build-Umgebung für native Tests, RustSec und Flatpak-Builds auf x86-64 und AArch64 auf Fedora 45 umgestellt. [Builder-Wiederherstellung](https://github.com/Certain1989/Broadcaster/pull/118) · [Fedora-Umstellung](https://github.com/Certain1989/Broadcaster/pull/120)
- Entwicklungs- und Produktions-Flatpaks verwenden dieselben verifizierten Fedora-Pakete, für jede Architektur gebaute und geprüfte Flatpak- und OSTree-Werkzeuge sowie verifizierte Flathub-Runtime-Downloads. Die Build-Prüfungen decken die Kompatibilität der Host-Werkzeuge und das Verhalten in der Sandbox ab. Diese Änderungen betreffen die Build-Umgebung. [Build- und Abhängigkeitswartung (Englisch)](dependency-maintenance.md#native-ci-build-environment) · [Dokumentationsupdate](https://github.com/Certain1989/Broadcaster/pull/121)
- Die CI verwendet ein anhand seiner Prüfsumme festgelegtes Fedora-Image im GHCR-Paket des Projekts. Das Paket enthält auch die zugehörigen Quellpakete und Lizenzhinweise. Die tägliche Überwachung prüft die gespeicherten Image- und Quellmanifeste getrennt von der Verfügbarkeit bei Fedora. Ein bei Quay entferntes Image unterbricht daher keine Builds, solange die geprüfte Kopie verfügbar ist. [Image-Aufbewahrung und Aktualisierung (Englisch)](fedora-ci-image-retention.md) · [Änderung zur Image-Aufbewahrung](https://github.com/Certain1989/Broadcaster/pull/125)

## Vollständige Rust-Abhängigkeitsupdates

| Crate | Bisher | Neu |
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

## Aktualisierung

Datenbankschema, stabile App-ID, Flatpak-Berechtigungen und GNOME Platform 51 bleiben unverändert. Das geprüfte eigenständige Flatpak für die passende Architektur im bisherigen Installationsbereich installieren, also mit `--user` oder `--system`. Die GNOME-Laufzeitumgebung weiterhin über Flatpak aktuell halten.

Siehe [Installationsanleitung](../README.de.md#broadcaster-installieren), [Release-Verifikation (Englisch)](release-verification.md) und [Versionshinweise zu v0.3.6](release-v0.3.6-notes.de.md).
