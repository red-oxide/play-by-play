<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# AGENTS.md

Instructions for coding agents working in this repository. The README and `docs/`
describe what Play by Play is; this file covers how to work on it.

## Layout

Everything is in `crates/pbpd`: a library, and two programs that use it.

- `model.rs`: what the API sends and takes, and what scans store
- `scan.rs`, `audio.rs`, `epub.rs`, `details.rs`: finding and reading books
- `align.rs`: matching places in the audio and the text
- `browse.rs`: grouping, filtering and sorting the library
- `db.rs`: SQLite, and the rules for whose progress wins
- `db/`: annotations, collections and sessions, in the same database
- `uploads.rs`: adding books to the library
- `api.rs`: the HTTP API; `control.rs`: what only root can do, on a Unix socket
- `app.rs`: shared state and scans; `covers.rs`, `lookup.rs`, `pairing.rs`
- `audiobookshelf.rs` reads its database in `pbp`, and `import.rs` takes it
  in on the server
- `organize.rs`: rearranging the library, in `pbp`
- `html.rs`: goes through HTML without building a tree; `files.rs`: opens and moves
  files without following links
- `server.rs`: connections and their time limits; `systemd.rs`: readiness, watchdog,
  socket activation
- `tests/server.rs`: the server as its clients see it; `tests/programs.rs`: both
  programs as they're run
- `fuzz/`: fuzz targets, outside the workspace
- `modules/nixos.nix`: `services.play-by-play`, tested in a VM by `nix/checks.nix`

## Commands

The `just` recipes run Cargo through `nix develop` outside the dev shell: `just test`,
`just lint`, `just fmt`, `just deny`, `just openapi`, `just coverage`, `just check`.
`just fuzz epub 300` fuzzes one target for five minutes. `just verify` is
everything CI checks.

## Rules

- **The server only reads the library**, but for `uploads.rs`, which is off by default and
  only adds files. Anything else that writes to it belongs in `pbp`, shows what it will do
  first, and can be undone.
- **Progress is never lost.** Missing files hide a book; nothing is deleted. Moved
  files are known by their fingerprint. Test both when changing scans.
- **The API is a contract** with apps in other repositories. Add to it freely;
  anything incompatible needs a new version. Run `just openapi` after changing a route
  or a type, and update `docs/api.md`.
- **Never edit a migration** in `db.rs` that was released; append one.
- **Reading a file may fail but not panic**, whatever is in it. Limit what's read into
  memory, and keep the time it takes in line with its size. What a fuzzer finds becomes a
  test.
- **Never follow a link in a library.** Open files with `files::open` and change them
  through `files::Library`: `pbp` is root, and others may write there. `SECURITY.md`
  says who's trusted with what.
- **Limit what one user can send**, in size and number, and don't hold the database for
  longer than one book takes: the watchdog counts on it.
- **Options**: a new one in `config.rs` goes in `contrib/play-by-play.toml` and
  `modules/nixos.nix` too.
- **Licensing (REUSE)**: every file needs an SPDX header like its neighbors'.
- **Formatting** comes from red-oxide/devfmt, without overrides here.
- **Dependencies**: don't add or update crates or pins unless asked. New ones have to
  pass `just deny` as it is.
- **Changelog**: record what users notice in `CHANGELOG.md`. Leave versions, tags and
  releases to the maintainer.
