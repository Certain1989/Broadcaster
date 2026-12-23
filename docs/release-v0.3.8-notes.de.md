<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.8 — Versionshinweise

Diese Version behebt Zuverlässigkeitsprobleme bei Playlists, Programmführern, der Datenbankwiederherstellung, Live-TV und der Wiedergabe. Neu sind eine Liste der Wiederherstellungskopien und eine Einstellung für die bevorzugte Mediathek-Qualität. Die deutsche Übersetzung ist jetzt vollständig. [Zuverlässigkeitskorrekturen](https://github.com/Certain1989/Broadcaster/pull/127) · [Unterbrochene Wiederherstellung](https://github.com/Certain1989/Broadcaster/pull/129)

## Programmführer

- Sender und Favoriten bleiben benutzbar, während ein großer Programmführer importiert wird. Broadcaster erstellt den neuen Programmführer in einer privaten temporären Datenbank und speichert ihn danach in einem kurzen Schritt. Ein fehlgeschlagener oder abgebrochener Import lässt den bisherigen Programmführer unverändert.
- Programmführer mit der üblichen Kopfzeile `<!DOCTYPE tv SYSTEM "xmltv.dtd">` werden angenommen. Die dort genannte Datei wird nie geladen.
- Sendungen von Sendern, die der Programmführer nicht aufführt, werden übersprungen und in einem Hinweis gezählt. Der übrige Programmführer bleibt nutzbar.
- Ein Programmführer, der auf einen anderen Import wartet, wird nicht mehr als fehlgeschlagen angezeigt.

## Playlists und Eigene Sender

- Sender, die mehrfach mit identischen Angaben vorkommen, behalten beim Aktualisieren der Playlist ihre Favoriten und Programmführer-Zuordnungen.
- Suche und Sortierung behandeln Groß- und Kleinschreibung sowie Buchstaben mit Akzenten und Umlaute richtig.
- Playlists in der älteren Textkodierung Windows-1252 lassen sich lesen. Ein Hinweis bittet darum, die Sendernamen zu prüfen.
- `User-Agent`- und `Referer`-Angaben hinter einer Streamadresse (`Adresse|User-Agent=...`) werden bei der Wiedergabe verwendet. Andere Optionen werden ignoriert.
- Senderlisten mit harmlosen `#EXT-X-`-Zeilen werden nicht mehr als HLS-Manifest abgelehnt.
- Die ersten Sender einer langen Liste erscheinen früher, und alle ihre Logos werden geladen.
- Fehlgeschlagene Aktionen, zum Beispiel das Speichern eines Favoriten, zeigen jetzt eine Meldung.

## Datenbank und Wiederherstellung

- Lässt sich die Datenbank nicht öffnen, bietet die Fehlerseite **Sicherung wiederherstellen** an. Die beschädigten Dateien bleiben unverändert erhalten.
- Ein Schreibvorgang, der durch einen Absturz oder Stromausfall unterbrochen wurde, wird beim nächsten Start zurückgenommen und nicht mehr als Beschädigung gemeldet.
- **Quellen verwalten → Sichern / Wiederherstellen → Wiederherstellungskopien verwalten** zeigt die Kopien, die Broadcaster aufbewahrt. Jede lässt sich nach einer Bestätigung löschen. Automatisch wird nichts gelöscht.
- Nach einer unterbrochenen Wiederherstellung prüft Broadcaster zuerst, welche Datei an der Stelle der Datenbank liegt, und überschreibt nie eine unbekannte Datei. Siehe [Speicherdokumentation](epg-sqlite-storage.de.md).

## Live-TV, Mediathek und Wiedergabe

- Die Programminformationen in Live-TV werden aktualisiert, wenn eine Sendung endet.
- Die Senderliste der Mediathek wird nach einer fehlgeschlagenen Anfrage erneut abgerufen.
- Der letzte sichtbare Live-Sender lässt sich nicht mehr ausblenden, weil eine leere Auswahl wieder alle Sender anzeigt.
- Links in Sendungsbeschreibungen werden richtig dargestellt.
- **Bevorzugte Qualität** in den Wiedergabe-Einstellungen legt die Qualität der Mediathek-Videos fest, die mit der Wiedergabetaste gestartet werden.
- In Netzen, die IPv4-Server über das Standardpräfix für NAT64 erreichen, werden öffentliche Adressen nicht mehr blockiert. Private Adressen hinter diesem Präfix bleiben gesperrt.

## Bekannte Einschränkung

Programmzeiten ohne Zeitzone werden weiterhin abgelehnt, weil jede Annahme das Programm verschieben könnte.

## Aktualisierung

Datenbankformat, stabile App-ID, Flatpak-Berechtigungen, GNOME Platform 51 und die Versionen der Abhängigkeiten bleiben unverändert. Das geprüfte eigenständige Flatpak für die passende Architektur im bisherigen Installationsbereich installieren, also mit `--user` oder `--system`.

- **Unterbrochene Wiederherstellung:** Wurde v0.3.7 oder älter unterbrochen, kurz nachdem die Datenbank durch eine Sicherung ersetzt worden war, behält v0.3.8 die wiederhergestellte Sicherung. Frühere Versionen kehrten zur vorherigen Datenbank zurück. Diese bleibt unter **Wiederherstellungskopien verwalten** verfügbar.
- **mpv-Argumente:** Ein einzelnes `--` in den mpv-Argumenten verhindert jetzt die Wiedergabe und führt zu einer erklärenden Meldung, weil es die Optionen für die Fernbedienung außer Kraft setzte. Es muss in den Einstellungen entfernt werden.

Siehe [Installationsanleitung](../README.de.md#broadcaster-installieren), [Release-Verifikation (Englisch)](release-verification.md) und [Versionshinweise zu v0.3.7](release-v0.3.7-notes.de.md).
