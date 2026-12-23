<!-- SPDX-FileCopyrightText: 2026 Broadcaster contributors -->
<!-- SPDX-License-Identifier: GPL-3.0-or-later -->

# Broadcaster v0.3.8 — release notes

This release fixes reliability problems in playlists, programme guides, database recovery, Live TV and playback. It adds a list of recovery copies and a setting for the preferred Mediathek quality, and completes the German translation. [Reliability fixes](https://github.com/Certain1989/Broadcaster/pull/127) · [Interrupted restore](https://github.com/Certain1989/Broadcaster/pull/129)

## Programme guides

- Channels and favourites stay usable while a large guide is imported. Broadcaster builds the new guide in a private temporary database and then saves it in one short step. A failed or cancelled import leaves the previous guide unchanged.
- Guides with the standard `<!DOCTYPE tv SYSTEM "xmltv.dtd">` header are accepted. The referenced file is never loaded.
- Programmes of channels that the guide does not declare are skipped and counted in a notice, so the rest of the guide can still be used.
- A guide that waits for another import is no longer shown as failed.

## Playlists and My Channels

- Channels that appear more than once with identical details keep their favourites and guide assignments when the playlist is refreshed.
- Search and sorting handle upper and lower case and accented letters correctly.
- Playlists in the older Windows-1252 text encoding can be read. A notice asks you to check the channel names.
- `User-Agent` and `Referer` values behind a stream address (`address|User-Agent=...`) are used for playback. Other options are ignored.
- Channel lists that contain harmless `#EXT-X-` lines are no longer rejected as HLS manifests.
- The first channels of a long list appear sooner, and all of its logos are loaded.
- Failed actions, such as saving a favourite, now show a message.

## Database and recovery

- If the database cannot be opened, the error page offers **Restore a Backup**. The damaged files are kept unchanged.
- A write that was interrupted by a crash or power loss is rolled back at the next start instead of being reported as corruption.
- **Manage Sources → Backup / Restore → Manage Recovery Copies** lists the copies that Broadcaster keeps. You can delete each one after a confirmation. Nothing is deleted automatically.
- If a restore was interrupted, Broadcaster checks which file is in place of the database before it continues, and never overwrites an unknown file. See the [storage documentation](epg-sqlite-storage.md).

## Live TV, Mediathek and playback

- Programme information in Live TV is updated when a programme ends.
- The Mediathek channel list is requested again after a failed request.
- The last visible live channel can no longer be hidden, because an empty selection shows all channels again.
- Links in programme descriptions are displayed correctly.
- **Preferred Quality** in the playback settings sets the quality of Mediathek videos started with the play button.
- On networks that reach IPv4 servers through the standard NAT64 prefix, public addresses are no longer blocked. Private addresses behind this prefix stay blocked.

## Known limitation

Guide times without a time zone are still refused, because any assumption could shift the schedule.

## Upgrading

The database format, stable application ID, Flatpak permissions, GNOME Platform 51 runtime and dependency versions are unchanged. Install the verified standalone Flatpak for your architecture in the same `--user` or `--system` scope as your existing installation.

- **Interrupted restore:** if v0.3.7 or earlier was interrupted just after it had replaced the database with a backup, v0.3.8 keeps the restored backup. Earlier versions returned to the previous database, which stays available under **Manage Recovery Copies**.
- **mpv arguments:** a bare `--` in the mpv arguments now prevents playback with an explanation, because it disabled the remote control options. Remove it in the preferences.

See the [installation instructions](../README.md#install-broadcaster), [release verification guide](release-verification.md) and [v0.3.7 release notes](release-v0.3.7-notes.md).
