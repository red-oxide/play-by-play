<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# Play by Play

A server for your audiobooks and ebooks that treats them as one book. Listen in
the car, read on the couch, and it knows the page you got to. Named for the
account of a game as it happens, spoken or written down.

It's made of a server (`pbpd`) and a command line tool to manage it
(`pbp`). There's no web interface: apps use its
[API](docs/api.md). There are no apps yet.

## What it does

- **One place in both formats.** It finds the audio's chapters in the ebook's table
  of contents and works out the places in between. Within a chapter that's an
  estimate, usually good to about a page. When it's off, an app can say which two
  places are the same, and the ones around it get better too.
- **The last place you were wins.** Not the last one sent, so a phone that was
  offline can't undo what you've read since. If you jump by accident, the places
  you left are there to go back to.
- **Reads what you have.** Details, covers and chapters from M4B, MP3, FLAC, Ogg
  and Opus files, EPUBs, `metadata.opf` and `metadata.json`. PDF, MOBI, AZW3, FB2
  and comics are served too, without matching places.
- **Looks books up when you ask.** On Audible (through Audnexus) or Open Library.
  What you change by hand or take from there is never undone by a scan.
- **Puts the library in order.** `pbp organize` gives each book
  [one folder](docs/library.md) for both formats. It shows every move first, and
  can take them back.
- **Takes over from Audiobookshelf**, with everyone's progress.
- **Keeps what you make of it.** Bookmarks and highlights, in both formats too.
  Collections, for yourself or for everyone. Time spent listening and reading, by day
  and book.
- **Only reads your library**, unless you let admins
  [upload to it](docs/library.md#uploads). Even then it only adds books. Files that go
  missing hide a book; its progress is there when they're back.

Files are sent as they are, never converted, so an app has to be able to play
them. Podcasts aren't supported.

## NixOS

Pin `github:red-oxide/play-by-play`, import `nixosModules.default`, then:

```nix
{
  services.play-by-play = {
    enable = true;
    libraries.books = "/srv/media/Books";
    # A group that can read it.
    extraGroups = [ "media" ];
    users = {
      chris.admin = true;
      anna = { };
    };
  };
}
```

It listens on `127.0.0.1:8490` without TLS, so put a reverse proxy in front of it, and
set `behindProxy`. With `socketActivation`, systemd keeps the port open while the server
restarts. It's restarted when it stops answering, and runs in a
[sandbox](SECURITY.md#whats-trusted) that only sees the library.
It backs its database up every day to `/var/lib/private/play-by-play/backups`.

Elsewhere, build it with `cargo build --release` and start it with
`pbpd --config` and a copy of
[`contrib/play-by-play.toml`](contrib/play-by-play.toml), or as a service with
[`contrib/play-by-play.service`](contrib/play-by-play.service).

## Setting it up

Run `pbp` as root.

1. `pbp status` shows how many books it found, how many it has in both
   formats, and the files it couldn't read.
1. Coming from Audiobookshelf? [Import first](#from-audiobookshelf), then organize.
1. `pbp organize` shows how it would arrange the library, and
   `pbp organize --apply` does it.
1. If an audiobook and its ebook weren't matched, which takes the same title and an
   author in common, `pbp merge dracula "dracula a novel"` puts them
   together.
1. Apps show a code to pair. `pbp approve K7W-4QX --user anna` lets one
   in.

To get better details, find the right recording and take it:

```console
# pbp lookup sourcery
B002V5D7KC  Sourcery by Terry Pratchett, read by A Reader (2008), 8h 12m
# pbp match sourcery B002V5D7KC --cover --chapters
```

Chapters are only taken when the recording is as long as yours.

## From Audiobookshelf

Keep the same library folders, let the first scan finish, then stop Audiobookshelf
and run:

```console
# pbp import-audiobookshelf /var/lib/audiobookshelf/config/absdatabase.sqlite --dry-run
```

It lists the books it can't find here, and users it can't match by name. Match
those with `--user theirs=ours`, and leave out `--dry-run` to do it. It brings over
details, chapters, covers, and everyone's places, bookmarks, playlists and listening
time. Collections become shared ones of the first admin's. Podcasts stay behind.
Audiobookshelf's files aren't changed.

Running it again is safe: whoever has been in a book here since keeps their place.

## License

[AGPL-3.0-only](LICENSES/AGPL-3.0-only.txt).
