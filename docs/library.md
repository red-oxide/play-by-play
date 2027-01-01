<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# The library

Every book has one folder, with its audio and its text. Books in a series are in a
folder for that, numbered.

```text
Books/
  Dracula/
    Dracula.m4b
    Dracula.epub
    cover.jpg
  Discworld/
    05 - Sourcery/
      Sourcery.epub
  Good Omens/
    CD 1/01.mp3
    CD 2/01.mp3
    metadata.json
```

- **A single file** is called after the book. The parts of a longer audiobook keep
  their names and disc folders, which put them in order.
- **Authors aren't in the names.** They're in the files, all of them, and a series
  with several authors stays together. Only books that share a title get theirs, as
  in `Persuasion (Jane Austen)`, and recordings by different people the narrator's,
  as in `Persuasion (Jane Austen) {A Reader}`.
- **Characters** that some systems don't take in names are replaced: `Title: More`
  is `Title - More`.

## Organizing

`pbp organize` prints what it would move. With `--apply` it moves it.
The library doesn't have to be like this for the server to work.

- It renames files and never copies or overwrites one. A book whose new place is
  taken is left alone, and it says so.
- Other files in a book's folder move with it. Folders are removed only once empty.
- Scans wait until it's done, and then know the books by their contents, so nobody
  loses their place.
- Details that only the old folders gave, usually the author, are written to a
  `metadata.json` in the new one.
- Every step is written to a log in `/var/log/play-by-play` before it's taken.
  `pbp organize --undo LOG` takes them back.

With separate libraries for audiobooks and ebooks, each is organized on its own, and
a book in both is still one book. `--into LIBRARY` brings them together in one. That
only works within a file system, so not between ZFS datasets.

Organize after importing from Audiobookshelf, not before: the import finds books by
where Audiobookshelf has them.

## What a scan makes of other layouts

- A folder with audio in it is one book, together with folders in it called `CD 1`,
  `Disc 2` and so on. An audio file right in the library is a book too.
- Ebooks in a folder with audio belong to that book. Otherwise each name is a book,
  which can be there as several types. EPUB is used first.
- An audiobook and an ebook are the same book if they're in one folder, share an
  ISBN or ASIN, or have the same title and an author in common.
- Details come from `metadata.json`, then a `.opf` file, then the files' own tags,
  then the folders: `Title`, `Series/05 - Title`, and Audiobookshelf's
  `Author/Title` and `Author/Series/Title`.
- Names starting with `.`, `@` or `#` are skipped, and links aren't followed.
