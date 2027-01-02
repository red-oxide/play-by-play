<!--
SPDX-FileCopyrightText: 2027 Chris Palmer
SPDX-License-Identifier: AGPL-3.0-only
-->

# The API

[`openapi.json`](openapi.json) has every route and type, and the server sends its own
at `/api/v1/openapi.json`. This is how they fit together.

## Getting in

1. `POST /pair` with the device's name. Show the `code` it returns.
1. Ask `GET /pair/{poll_id}` every few seconds. It answers 202 until an admin
   approves the code, then 200 with the token, once. 404 means it expired.
1. Send the token as `Authorization: Bearer …`. For media players that can't, GET
   requests also take it in a `play_by_play_token` cookie.

Errors are `{"error": "…"}`, written to be shown. 401 means the token was revoked:
pair again.

A few devices can wait at once from one address; 429 means to try again later.

## Limits

A body can be 1 MB, a cover 20 MB, and a file what its upload said. A `locator` can be
16 KB and an `href` 4 KB, a collection 5,000 books, and a book 10,000 chapters. Details
can be 1,000 characters each and a description 65,000. Anything larger is a 413 or a 422.

A connection is closed after 30 seconds without a request, after 60 without more of a
body it's sending, and after 15 minutes without reading the answer. A player that was
paused for that long asks for the rest with a range.

## Keeping a copy

`GET /changes?since=0` returns the whole library and the reader's progress in pages.
Keep `next`, ask again while `more` is true, and later ask for what's new since.
Books in `removed` are gone, and so is the progress of those in `cleared`. Annotations
and collections come the same way, with `removed_annotations` and
`removed_collections`. If `next`
comes back lower than `since`, the server was restored from a backup: start over.

`GET /events` stays open and sends the newest `seq` after every change, as
server-sent events. Ask `/changes` then.

Everything else about a book (files, chapters, contents) is at `GET /books/{id}`.
Fetch it again when the book's `seq` goes up.

## Browsing

An app that doesn't keep a copy can ask for the library already grouped:

- `GET /series`: each series with its books in reading order, how far the reader is in
  each, how many they finished, and the `next` one.
- `GET /authors` and `GET /narrators`: people by last name, with their books.
- `GET /genres`: genres, with how many books are in each.
- `GET /books`: a flat list, with filters that go together, such as
  `/books?author=Terry Pratchett&status=unread`. There's `q`, `author`, `narrator`,
  `series`, `genre` and `status` (`unread`, `reading` or `finished`). `sort` is
  `title`, `added` or `read`.

Names match whatever their case, punctuation and order: "J.R.R. Tolkien" is "Tolkien,
J. R. R.". Initials and full names stay apart, as "J. Smith" could be anyone. An admin
can correct a name with `PATCH /books/{id}`.

Groups hold what `/books` does, so refresh them when `/events` says something changed.

## Playing and reading

- An audiobook is one timeline, whatever its files. Each file has the `start` it has
  in the book, and is at `/books/{id}/audio/{index}`. Ranges work.
- The ebook is at `/books/{id}/text`, whole.
- `/books/{id}/cover?width=400&v={cover}` can be cached for good, as `cover` changes
  with the image.

## Progress

`PUT /books/{id}/progress` with either of:

```json
{ "at": "2027-01-01T20:00:00Z", "audio": 320.5 }
```

```json
{
  "at": "2027-01-01T20:00:00Z",
  "text": { "href": "OEBPS/ch2.xhtml", "progression": 0.5 }
}
```

- `at` is when the reader was there. Keep it with the place while offline, and send
  it whenever you can. Only the newest is needed.
- The answer has the place in both formats. `format` says which one is exact.
- `accepted: false` means another device was there later. Go to the `progress` in
  the answer, or ask the reader.
- `href`, `progression` and `total` are a Readium Locator's `href`, `progression` and
  `totalProgression`. Put anything else you need back in `locator`. Ebooks other than
  EPUBs only have `total`.
- A book is finished when it gets to the end, or with `finished: true`. It stays so
  until `finished: false`, for reading it again.

## Bookmarks, highlights and collections

The client makes up a UUID for each and sends all of it with `PUT /annotations/{id}` or
`PUT /collections/{id}`. So it can be made offline, and sent twice without harm.

- As with progress, send when it was `changed`. The latest wins: `accepted: false` comes
  with the newer one, and 410 means it was deleted since.
- Deletions take `?at=` for the same reason.
- An annotation is made in the audio or the text, like progress, and comes back with both
  places. A highlight has an end as well. `quote`, `note` and `color` are yours to use.
- A collection is private unless it's `shared`. Everyone sees a shared one, and its
  `owner` and admins can change it. `GET /collections/{id}` has its books in order.

## Time spent

While someone listens or reads, send `PUT /sessions/{id}` every minute or so, with a
UUID for that sitting. `seconds` is the time without pauses, by the clock. Sending it
again with the same id and a later `ended` lets it grow.

`GET /stats?tz=America/New_York&from=2027-01-01` adds it up by day and by book, with
streaks. Progress isn't counted by itself, so without sessions there's nothing to add.

## Adding books

Only for admins, and only when `uploads` is true in `GET /me`.

1. `POST /uploads` with the names and sizes of one book's files. Add `details` for what
   they don't say, and `book` if it's the other format of one that's here.
1. `PUT /uploads/{id}/files/{index}` with each file as the body. If that's cut off, ask
   `GET /uploads/{id}` how much was `received` and send the rest with `?offset=`.
1. `POST /uploads/{id}/finish` returns the book. An error there leaves the upload as it
   is, to fix or `DELETE`.

## Switching formats

Take the other format's place from the progress. `matched_by` on the book says what to
expect of it:

- `chapters`: the audio's chapters were found in the table of contents. Usually
  within a page or so.
- `length`: only by how far through the book it is. Expect to be pages off, and say
  so.

To fix a wrong one, let the reader find the same place in both and `POST /books/{id}/places` with it. `GET /books/{id}/place` converts a place without moving
the reader, for a preview.
