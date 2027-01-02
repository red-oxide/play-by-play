<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# Changelog

All notable changes to Play by Play. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions are
[calendar versions](https://calver.org/), `YY.MINOR.PATCH`.

## [27.0.0] - Unreleased

### Added

- `pbpd`, which finds audiobooks and ebooks, serves them to paired devices,
  and keeps each reader's place.
- One place in both formats, matched by chapters, and by hand where that's off.
- Books by series in reading order, by author, narrator and genre, and filtered by
  those and by what's unread.
- Bookmarks and highlights, collections, and time spent listening and reading.
- Uploads by admins, into a library you choose. Off by default.
- `pbp`, to approve devices, look books up, and merge or split them.
- `pbp organize`, for a folder per book with both formats in it, and
  `--undo`.
- `pbp import-audiobookshelf`, with progress, bookmarks, collections, playlists and
  listening time.
- `services.play-by-play` for NixOS, with daily backups, a watchdog, and socket activation
  if you want it.
