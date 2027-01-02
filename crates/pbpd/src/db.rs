// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! SQLite storage. Books and progress carry `seq`, a counter that goes up with
//! every change, so clients can ask for what's new since the last one they saw.

mod annotations;
mod collections;
mod sessions;

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    align::Alignment,
    audio,
    browse::Statuses,
    details::Edits,
    model::{
        Audio, AudioFile, Book, BookSummary, Changes, Chapter, Details, Device, Format, MatchedBy,
        PastPlace, Place, Progress, ProgressResult, ProgressUpdate, ReadingStatus, Scanned, Text,
        TextHeading, TextPlace,
    },
    scan::OnShelf,
};

/// Schema changes, applied in order. `PRAGMA user_version` records how many
/// have run. Never edit one that has shipped; append a new one.
const MIGRATIONS: &[&str] = &[
    // 1: the original schema. Times are in milliseconds.
    r"
    CREATE TABLE counter (seq INTEGER NOT NULL) STRICT;
    INSERT INTO counter VALUES (0);

    CREATE TABLE books (
        id         TEXT PRIMARY KEY,
        -- From the files, with the edits on top.
        details    TEXT NOT NULL,
        sort_title TEXT NOT NULL,
        edits      TEXT NOT NULL DEFAULT '{}',
        -- Instead of the files' own.
        chapters   TEXT,
        -- A file name in the covers folder, instead of the files' own.
        cover      TEXT,
        -- How the audio and the text line up, when there are both.
        alignment  TEXT,
        available  INTEGER NOT NULL,
        added      INTEGER NOT NULL,
        seq        INTEGER NOT NULL UNIQUE
    ) STRICT;

    -- A book in one format.
    CREATE TABLE editions (
        id          INTEGER PRIMARY KEY,
        book        TEXT NOT NULL REFERENCES books (id),
        format      TEXT NOT NULL CHECK (format IN ('audio', 'text')),
        library     TEXT NOT NULL,
        path        TEXT NOT NULL,
        stamp       TEXT NOT NULL,
        fingerprint TEXT NOT NULL,
        scanned     TEXT NOT NULL,
        duration    REAL,
        type        TEXT NOT NULL,
        missing     INTEGER NOT NULL DEFAULT 0,
        UNIQUE (path, format),
        UNIQUE (book, format)
    ) STRICT;

    CREATE TABLE removed (
        book TEXT PRIMARY KEY,
        seq  INTEGER NOT NULL UNIQUE
    ) STRICT;

    -- The same place in both formats, matched by hand.
    CREATE TABLE places (
        id     INTEGER PRIMARY KEY,
        book   TEXT NOT NULL REFERENCES books (id),
        audio  REAL NOT NULL,
        offset REAL NOT NULL
    ) STRICT;
    CREATE INDEX places_by_book ON places (book);

    CREATE TABLE progress (
        user     TEXT NOT NULL,
        book     TEXT NOT NULL REFERENCES books (id),
        format   TEXT NOT NULL,
        audio    REAL,
        text     TEXT,
        fraction REAL NOT NULL,
        started  INTEGER NOT NULL,
        finished INTEGER,
        at       INTEGER NOT NULL,
        device   TEXT NOT NULL,
        cleared  INTEGER NOT NULL DEFAULT 0,
        seq      INTEGER NOT NULL UNIQUE,
        PRIMARY KEY (user, book)
    ) STRICT;

    CREATE TABLE history (
        id     INTEGER PRIMARY KEY,
        user   TEXT NOT NULL,
        book   TEXT NOT NULL REFERENCES books (id),
        at     INTEGER NOT NULL,
        device TEXT NOT NULL,
        audio  REAL,
        text   TEXT
    ) STRICT;
    CREATE INDEX history_by_book ON history (user, book, at);

    CREATE TABLE devices (
        id      INTEGER PRIMARY KEY,
        user    TEXT NOT NULL,
        name    TEXT NOT NULL,
        token   TEXT NOT NULL UNIQUE,
        created INTEGER NOT NULL,
        seen    INTEGER
    ) STRICT;
    ",
    // 2: bookmarks and highlights, collections, and time spent. Ids are the
    // clients' own, and deleted rows stay so that other devices hear of it.
    r"
    CREATE TABLE annotations (
        user      TEXT NOT NULL,
        id        TEXT NOT NULL,
        book      TEXT NOT NULL REFERENCES books (id),
        kind      TEXT NOT NULL CHECK (kind IN ('bookmark', 'highlight')),
        audio     REAL,
        text      TEXT,
        fraction  REAL NOT NULL,
        end_audio REAL,
        end_text  TEXT,
        quote     TEXT,
        note      TEXT,
        color     TEXT,
        created   INTEGER NOT NULL,
        changed   INTEGER NOT NULL,
        deleted   INTEGER NOT NULL DEFAULT 0,
        seq       INTEGER NOT NULL UNIQUE,
        PRIMARY KEY (user, id)
    ) STRICT;
    CREATE INDEX annotations_by_book ON annotations (book);

    CREATE TABLE collections (
        id          TEXT PRIMARY KEY,
        owner       TEXT NOT NULL,
        name        TEXT NOT NULL,
        description TEXT,
        shared      INTEGER NOT NULL,
        -- Ids of books, in order.
        books       TEXT NOT NULL,
        created     INTEGER NOT NULL,
        changed     INTEGER NOT NULL,
        deleted     INTEGER NOT NULL DEFAULT 0,
        seq         INTEGER NOT NULL UNIQUE
    ) STRICT;

    CREATE TABLE sessions (
        user    TEXT NOT NULL,
        id      TEXT NOT NULL,
        book    TEXT NOT NULL REFERENCES books (id),
        format  TEXT NOT NULL,
        started INTEGER NOT NULL,
        ended   INTEGER NOT NULL,
        seconds REAL NOT NULL,
        device  TEXT NOT NULL,
        PRIMARY KEY (user, id)
    ) STRICT;
    CREATE INDEX sessions_by_start ON sessions (user, started);
    CREATE INDEX sessions_by_book ON sessions (book);
    ",
];

/// Most changes sent at once.
const PAGE: i64 = 500;
/// How many places matched by hand are kept for a book: the newest.
const MOST_PLACES: i64 = 100;
/// Places kept to go back to, for each reader and book.
const HISTORY: i64 = 50;
/// Coming back after this long starts a new sitting, in milliseconds.
const SITTING: i64 = 10 * 60 * 1000;
/// Seconds of audio that may be left in a finished book.
const CREDITS: f64 = 30.0;

pub struct Db(Connection);

pub struct Edition {
    pub library: String,
    pub path: PathBuf,
    pub format: Format,
    pub stamp: String,
    pub fingerprint: String,
}

/// An edition from an earlier scan.
pub struct Known {
    pub id: i64,
    pub library: String,
    pub path: PathBuf,
    pub format: Format,
    pub stamp: String,
    pub fingerprint: String,
    pub missing: bool,
}

/// What a request got wrong, as opposed to what went wrong here.
#[derive(Debug, PartialEq)]
pub enum Refusal {
    NotFound,
    Invalid(String),
    /// Something has to change first.
    Conflict(String),
    /// It's someone else's.
    Forbidden,
    /// It was deleted since.
    Gone,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Refusal::NotFound => f.write_str("there's no such thing"),
            Refusal::Invalid(problem) | Refusal::Conflict(problem) => f.write_str(problem),
            Refusal::Forbidden => f.write_str("that's someone else's"),
            Refusal::Gone => f.write_str("it was deleted since"),
        }
    }
}

pub type Answer<T> = Result<Result<T, Refusal>>;

/// A book's editions, as read.
struct Editions {
    audio: Option<Scanned>,
    text: Option<Scanned>,
    alignment: Option<Alignment>,
}

/// Progress as stored: only the place in `format` is there.
struct Stored {
    format: Format,
    audio: Option<f64>,
    text: Option<TextPlace>,
    fraction: f64,
    started: i64,
    finished: Option<i64>,
    at: i64,
    device: String,
    cleared: bool,
    seq: i64,
}

fn json<T: DeserializeOwned>(row: &Row, column: &str) -> rusqlite::Result<T> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn json_or_null<T: DeserializeOwned>(row: &Row, column: &str) -> rusqlite::Result<Option<T>> {
    match row.get_ref(column)? {
        rusqlite::types::ValueRef::Null => Ok(None),
        _ => json(row, column).map(Some),
    }
}

fn text<T: Serialize>(value: &T) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

fn time(milliseconds: i64) -> Timestamp {
    Timestamp::from_millisecond(milliseconds).unwrap_or_default()
}

fn format(name: &str) -> Format {
    if name == "audio" {
        Format::Audio
    } else {
        Format::Text
    }
}

fn next_seq(tx: &Transaction) -> Result<i64> {
    Ok(
        tx.query_row("UPDATE counter SET seq = seq + 1 RETURNING seq", [], |r| {
            r.get(0)
        })?,
    )
}

fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("{} isn't UTF-8", path.display()))
}

fn stored(row: &Row) -> rusqlite::Result<Stored> {
    Ok(Stored {
        format: format(&row.get::<_, String>("format")?),
        audio: row.get("audio")?,
        text: json_or_null(row, "text")?,
        fraction: row.get("fraction")?,
        started: row.get("started")?,
        finished: row.get("finished")?,
        at: row.get("at")?,
        device: row.get("device")?,
        cleared: row.get("cleared")?,
        seq: row.get("seq")?,
    })
}

/// The cover of a book: one that was set, else its audio's, else its text's.
fn cover_version(own: Option<&str>, editions: &[Option<&Scanned>]) -> Option<String> {
    own.map(str::to_owned).or_else(|| {
        let mut covers = editions.iter().flatten().filter_map(|e| e.cover.as_ref());
        covers.next().map(|c| c.version.clone())
    })
}

const SUMMARY: &str = "
    SELECT b.id, b.details, b.cover, b.added, b.seq, a.duration, t.type,
        json_extract(a.scanned, '$.cover.version') AS audio_cover,
        json_extract(t.scanned, '$.cover.version') AS text_cover
    FROM books b
    LEFT JOIN editions a ON a.book = b.id AND a.format = 'audio' AND NOT a.missing
    LEFT JOIN editions t ON t.book = b.id AND t.format = 'text' AND NOT t.missing";

fn summary(row: &Row) -> rusqlite::Result<BookSummary> {
    let details: Details = json(row, "details")?;
    let covers: [Option<String>; 3] = [
        row.get("cover")?,
        row.get("audio_cover")?,
        row.get("text_cover")?,
    ];
    Ok(BookSummary {
        id: row.get("id")?,
        title: details.title,
        subtitle: details.subtitle,
        authors: details.authors,
        narrators: details.narrators,
        series: details.series,
        genres: details.genres,
        year: details.year,
        duration: row.get("duration")?,
        text_type: row.get("type")?,
        cover: covers.into_iter().flatten().next(),
        added: time(row.get("added")?),
        seq: row.get("seq")?,
    })
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        let connection =
            Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::set_up(connection)
    }

    pub fn in_memory() -> Result<Db> {
        Self::set_up(Connection::open_in_memory()?)
    }

    fn set_up(mut connection: Connection) -> Result<Db> {
        connection.busy_timeout(Duration::from_secs(10))?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "foreign_keys", true)?;
        let done: i64 = connection.pragma_query_value(None, "user_version", |r| r.get(0))?;
        let done = usize::try_from(done)?;
        if done > MIGRATIONS.len() {
            bail!("the database is from a newer version of Play by Play");
        }
        for (number, migration) in MIGRATIONS.iter().enumerate().skip(done) {
            let tx = connection.transaction()?;
            tx.execute_batch(migration)?;
            tx.pragma_update(None, "user_version", i64::try_from(number + 1)?)?;
            tx.commit()?;
        }
        Ok(Db(connection))
    }

    pub fn ping(&self) -> Result<()> {
        Ok(self.0.query_row("SELECT 1", [], |_| Ok(()))?)
    }

    /// The newest change.
    pub fn seq(&self) -> Result<i64> {
        Ok(self
            .0
            .query_row("SELECT seq FROM counter", [], |r| r.get(0))?)
    }

    /// Writes a consistent copy.
    pub fn back_up(&self, to: &Path) -> Result<()> {
        self.0.execute("VACUUM INTO ?", [path_text(to)?])?;
        Ok(())
    }

    // Scans

    pub fn known(&self) -> Result<Vec<Known>> {
        let mut query = self.0.prepare(
            "SELECT id, library, path, format, stamp, fingerprint, missing FROM editions",
        )?;
        let rows = query.query_map([], |r| {
            Ok(Known {
                id: r.get(0)?,
                library: r.get(1)?,
                path: r.get::<_, String>(2)?.into(),
                format: format(&r.get::<_, String>(3)?),
                stamp: r.get(4)?,
                fingerprint: r.get(5)?,
                missing: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Every book, for new files to join. A format whose files are missing
    /// counts as one it lacks.
    pub fn shelf(&self) -> Result<Vec<OnShelf>> {
        let mut query = self.0.prepare(
            "SELECT b.id, b.details, a.path, t.path FROM books b
             LEFT JOIN editions a ON a.book = b.id AND a.format = 'audio' AND NOT a.missing
             LEFT JOIN editions t ON t.book = b.id AND t.format = 'text' AND NOT t.missing",
        )?;
        let rows = query.query_map([], |r| {
            Ok(OnShelf {
                id: r.get(0)?,
                details: json(r, "details")?,
                audio: r.get::<_, Option<String>>(2)?.map(Into::into),
                text: r.get::<_, Option<String>>(3)?.map(Into::into),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Adds files to a book, or to a new one. Returns its id.
    pub fn add_edition(
        &mut self,
        book: Option<&str>,
        edition: &Edition,
        scanned: &Scanned,
    ) -> Result<String> {
        let tx = self.0.transaction()?;
        let id = if let Some(id) = book {
            // These take the place of files that are gone.
            tx.execute(
                "DELETE FROM editions WHERE book = ? AND format = ? AND missing",
                params![id, edition.format.name()],
            )?;
            id.to_owned()
        } else {
            new_book(&tx, &scanned.details, Timestamp::now().as_millisecond())?
        };
        tx.execute(
            "INSERT INTO editions
                (book, format, library, path, stamp, fingerprint, scanned, duration, type)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                edition.format.name(),
                edition.library,
                path_text(&edition.path)?,
                edition.stamp,
                edition.fingerprint,
                text(scanned)?,
                (edition.format == Format::Audio).then_some(scanned.duration),
                kind(scanned),
            ],
        )?;
        refresh(&tx, &id)?;
        tx.commit()?;
        Ok(id)
    }

    /// Files that changed, or moved.
    pub fn update_edition(&mut self, id: i64, edition: &Edition, scanned: &Scanned) -> Result<()> {
        let tx = self.0.transaction()?;
        // A forgotten book may have been at the new path.
        tx.execute(
            "DELETE FROM editions WHERE path = ? AND format = ? AND id != ? AND missing",
            params![path_text(&edition.path)?, edition.format.name(), id],
        )?;
        let book: String = tx.query_row(
            "UPDATE editions SET library = ?, path = ?, stamp = ?, fingerprint = ?, scanned = ?,
                duration = ?, type = ?, missing = 0
             WHERE id = ? RETURNING book",
            params![
                edition.library,
                path_text(&edition.path)?,
                edition.stamp,
                edition.fingerprint,
                text(scanned)?,
                (edition.format == Format::Audio).then_some(scanned.duration),
                kind(scanned),
                id,
            ],
            |r| r.get(0),
        )?;
        refresh(&tx, &book)?;
        Ok(tx.commit()?)
    }

    /// Hides or shows files. Nothing is deleted, so progress is still there if
    /// they come back.
    pub fn set_missing(&mut self, id: i64, missing: bool) -> Result<()> {
        let tx = self.0.transaction()?;
        let book: String = tx.query_row(
            "UPDATE editions SET missing = ? WHERE id = ? RETURNING book",
            params![missing, id],
            |r| r.get(0),
        )?;
        refresh(&tx, &book)?;
        Ok(tx.commit()?)
    }

    /// Hides the books of libraries that are no longer in the configuration.
    pub fn keep_libraries(&mut self, names: &[&str]) -> Result<()> {
        for known in self.known()? {
            if !known.missing && !names.contains(&known.library.as_str()) {
                self.set_missing(known.id, true)?;
            }
        }
        Ok(())
    }

    // Books

    pub fn books(&self) -> Result<Vec<BookSummary>> {
        let sql = format!("{SUMMARY} WHERE b.available ORDER BY b.sort_title, b.id");
        let mut query = self.0.prepare(&sql)?;
        let rows = query.query_map([], summary)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn book(&self, id: &str, user: &str) -> Result<Option<Book>> {
        let row = self
            .0
            .query_row(
                "SELECT details, edits, chapters, cover, added, seq FROM books
                 WHERE id = ? AND available",
                [id],
                |r| {
                    Ok((
                        json::<Details>(r, "details")?,
                        json::<Edits>(r, "edits")?,
                        json_or_null::<Vec<Chapter>>(r, "chapters")?,
                        r.get::<_, Option<String>>("cover")?,
                        r.get::<_, i64>("added")?,
                        r.get::<_, i64>("seq")?,
                    ))
                },
            )
            .optional()?;
        let Some((details, edits, chapters, cover, added, seq)) = row else {
            return Ok(None);
        };
        let editions = editions(&self.0, id)?;
        let progress = self.progress(id, user)?;
        let cover = cover_version(
            cover.as_deref(),
            &[editions.audio.as_ref(), editions.text.as_ref()],
        );
        let audio = editions.audio.map(|scanned| Audio {
            duration: scanned.duration,
            chapters: chapters.unwrap_or(scanned.chapters),
            files: scanned
                .files
                .into_iter()
                .enumerate()
                .map(|(index, file)| AudioFile {
                    index,
                    mime: audio::mime(&file.path).unwrap_or_default().to_owned(),
                    name: file.name,
                    size: file.size,
                    start: file.start,
                    duration: file.duration,
                })
                .collect(),
        });
        let text = editions.text.map(|scanned| {
            let kind = kind(&scanned);
            let index = scanned.text.unwrap_or_default();
            let file = scanned.files.into_iter().next();
            #[allow(clippy::cast_precision_loss)]
            let total = |start: u64| start as f64 / index.length.max(1) as f64;
            Text {
                mime: text_mime(&kind).to_owned(),
                kind,
                name: file.as_ref().map(|f| f.name.clone()).unwrap_or_default(),
                size: file.map_or(0, |f| f.size),
                contents: index
                    .headings
                    .iter()
                    .map(|h| TextHeading {
                        title: h.title.clone(),
                        depth: h.depth,
                        href: h.href.clone(),
                        total: total(h.start),
                    })
                    .collect(),
            }
        });
        Ok(Some(Book {
            id: id.to_owned(),
            details,
            edited: edits.keys().cloned().collect(),
            matched_by: editions.alignment.map(|a| a.matched_by),
            audio,
            text,
            cover,
            progress,
            added: time(added),
            seq,
        }))
    }

    /// The file to send for a book: the audio at an index, or the text.
    pub fn file(
        &self,
        id: &str,
        format: Format,
        index: usize,
    ) -> Result<Option<(PathBuf, String)>> {
        let editions = editions(&self.0, id)?;
        Ok(match format {
            Format::Audio => editions
                .audio
                .and_then(|s| s.files.into_iter().nth(index))
                .map(|f| {
                    let mime = audio::mime(&f.path).unwrap_or("application/octet-stream");
                    (f.path, mime.to_owned())
                }),
            Format::Text => editions.text.and_then(|s| {
                let mime = text_mime(&kind(&s)).to_owned();
                Some((s.files.into_iter().next()?.path, mime))
            }),
        })
    }

    /// The name of a cover that was set, else the file with one in it, and its
    /// version.
    pub fn cover(&self, id: &str) -> Result<Option<(CoverAt, String)>> {
        let own: Option<Option<String>> = self
            .0
            .query_row(
                "SELECT cover FROM books WHERE id = ? AND available",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(own) = own else {
            return Ok(None);
        };
        if let Some(name) = own {
            return Ok(Some((CoverAt::Set(name.clone()), name)));
        }
        let editions = editions(&self.0, id)?;
        let mut covers = [editions.audio, editions.text]
            .into_iter()
            .flatten()
            .filter_map(|s| s.cover);
        Ok(covers.next().map(|c| (CoverAt::File(c.path), c.version)))
    }

    /// Sets a cover by its name, or goes back to the files' own. Returns the one
    /// it replaces.
    pub fn set_cover(&mut self, id: &str, name: Option<&str>) -> Answer<Option<String>> {
        let tx = self.0.transaction()?;
        let Some(before) = tx
            .query_row("SELECT cover FROM books WHERE id = ?", [id], |r| r.get(0))
            .optional()?
        else {
            return Ok(Err(Refusal::NotFound));
        };
        tx.execute("UPDATE books SET cover = ? WHERE id = ?", params![name, id])?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(before))
    }

    /// The covers that were set and are still some book's.
    pub fn covers_in_use(&self) -> Result<HashSet<String>> {
        let mut query = self
            .0
            .prepare("SELECT cover FROM books WHERE cover IS NOT NULL")?;
        let rows = query.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Changes details; null takes an edit back.
    pub fn edit(&mut self, id: &str, changes: Edits) -> Answer<()> {
        let tx = self.0.transaction()?;
        let edits = tx
            .query_row("SELECT edits FROM books WHERE id = ?", [id], |r| {
                json::<Edits>(r, "edits")
            })
            .optional()?;
        let Some(mut edits) = edits else {
            return Ok(Err(Refusal::NotFound));
        };
        // Checked with the nulls in, so that a mistyped name isn't let through.
        let known = Details {
            title: "-".into(),
            ..Details::default()
        };
        let set: Edits = changes
            .iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let fields = serde_json::to_value(&known)?;
        if let Some(wrong) = changes.keys().find(|k| fields.get(k.as_str()).is_none()) {
            return Ok(Err(Refusal::Invalid(format!(
                "{wrong} isn't a detail of a book"
            ))));
        }
        if let Err(problem) = known.with(&set) {
            return Ok(Err(Refusal::Invalid(problem.to_string())));
        }
        for (key, value) in changes {
            if value.is_null() {
                edits.remove(&key);
            } else {
                edits.insert(key, value);
            }
        }
        tx.execute(
            "UPDATE books SET edits = ? WHERE id = ?",
            params![text(&edits)?, id],
        )?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    /// Replaces the chapters, or goes back to the files' own.
    pub fn set_chapters(&mut self, id: &str, chapters: Option<&[Chapter]>) -> Answer<()> {
        let tx = self.0.transaction()?;
        let Some(audio) = editions(&tx, id)?.audio else {
            return Ok(Err(Refusal::NotFound));
        };
        let in_order = |list: &[Chapter]| {
            list.windows(2).all(|w| w[0].start < w[1].start)
                && list
                    .iter()
                    .all(|c| (0.0..audio.duration).contains(&c.start))
        };
        let long = |c: &Chapter| c.title.chars().count() > 1000;
        if chapters.is_some_and(|c| c.len() > audio::MOST_CHAPTERS || c.iter().any(long)) {
            let problem = "that's too many chapters, or one has too long a title";
            return Ok(Err(Refusal::Invalid(problem.to_owned())));
        }
        if chapters.is_some_and(|c| !in_order(c)) {
            let problem = "chapters have to be in order and start before the book ends";
            return Ok(Err(Refusal::Invalid(problem.to_owned())));
        }
        let chapters = chapters.map(|c| text(&c)).transpose()?;
        tx.execute(
            "UPDATE books SET chapters = ? WHERE id = ?",
            params![chapters, id],
        )?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    /// Puts the one format of `other` in the book that lacks it.
    pub fn merge(&mut self, id: &str, other: &str) -> Answer<()> {
        let tx = self.0.transaction()?;
        let formats = |id: &str| -> Result<Vec<String>> {
            // Files that are missing don't stand in the way.
            tx.execute(
                "DELETE FROM editions WHERE book = ?1 AND missing AND EXISTS
                    (SELECT 1 FROM editions WHERE book = ?1 AND NOT missing)",
                [id],
            )?;
            let mut query = tx.prepare("SELECT format FROM editions WHERE book = ?")?;
            let rows = query.query_map([id], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        let (ours, theirs) = (formats(id)?, formats(other)?);
        if ours.is_empty() || theirs.is_empty() {
            return Ok(Err(Refusal::NotFound));
        }
        if id == other || ours.len() != 1 || theirs.len() != 1 || ours == theirs {
            let problem = "one has to be an audiobook and the other an ebook";
            return Ok(Err(Refusal::Invalid(problem.to_owned())));
        }
        tx.execute("UPDATE editions SET book = ? WHERE book = ?", [id, other])?;
        // Whoever was in both keeps the newer place.
        tx.execute(
            "DELETE FROM progress WHERE book = ?1 AND EXISTS
                (SELECT 1 FROM progress o WHERE o.user = progress.user AND o.book = ?2
                 AND o.at > progress.at)",
            [id, other],
        )?;
        let mut moving = tx.prepare("SELECT user FROM progress WHERE book = ?")?;
        let users: Vec<String> = moving
            .query_map([other], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        drop(moving);
        for user in users {
            tx.execute(
                "UPDATE OR IGNORE progress SET book = ?, seq = ? WHERE user = ? AND book = ?",
                params![id, next_seq(&tx)?, user, other],
            )?;
        }
        tx.execute("DELETE FROM progress WHERE book = ?", [other])?;
        tx.execute("UPDATE history SET book = ? WHERE book = ?", [id, other])?;
        tx.execute("DELETE FROM places WHERE book = ?", [other])?;
        annotations::move_to(&tx, other, id, false)?;
        collections::replace(&tx, other, id)?;
        tx.execute("UPDATE sessions SET book = ? WHERE book = ?", [id, other])?;
        tx.execute("DELETE FROM books WHERE id = ?", [other])?;
        tx.execute(
            "INSERT INTO removed (book, seq) VALUES (?, ?)",
            params![other, next_seq(&tx)?],
        )?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    /// Makes the text a book of its own, and returns its id. Scans leave the two
    /// apart from then on. Progress stays with the audio unless it's in the text.
    pub fn split(&mut self, id: &str) -> Answer<String> {
        let tx = self.0.transaction()?;
        let editions = editions(&tx, id)?;
        let (Some(_), Some(text)) = (editions.audio, editions.text) else {
            return Ok(Err(Refusal::Invalid("it isn't in both formats".to_owned())));
        };
        let new = new_book(&tx, &text.details, Timestamp::now().as_millisecond())?;
        tx.execute(
            "UPDATE editions SET book = ? WHERE book = ? AND format = 'text'",
            [&new, id],
        )?;
        tx.execute("DELETE FROM places WHERE book = ?", [id])?;
        let mut moving =
            tx.prepare("SELECT user FROM progress WHERE book = ? AND format = 'text'")?;
        let users: Vec<String> = moving
            .query_map([id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        drop(moving);
        for user in users {
            // The audio's devices need to hear it's gone there.
            tx.execute(
                "INSERT INTO progress SELECT user, ?, format, audio, text, fraction, started,
                    finished, at, device, cleared, ? FROM progress WHERE user = ? AND book = ?",
                params![new, next_seq(&tx)?, user, id],
            )?;
            tx.execute(
                "UPDATE progress SET cleared = 1, seq = ? WHERE user = ? AND book = ?",
                params![next_seq(&tx)?, user, id],
            )?;
        }
        annotations::move_to(&tx, id, &new, true)?;
        tx.execute(
            "UPDATE sessions SET book = ? WHERE book = ? AND format = 'text'",
            [&new, id],
        )?;
        refresh(&tx, &new)?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(new))
    }

    // Places in both formats

    /// The place in the other format.
    pub fn convert(
        &self,
        id: &str,
        audio: Option<f64>,
        text: Option<&TextPlace>,
    ) -> Answer<(Place, MatchedBy)> {
        let editions = editions(&self.0, id)?;
        if editions.audio.is_none() && editions.text.is_none() {
            return Ok(Err(Refusal::NotFound));
        }
        let (Some(map), Some(index)) = (
            &editions.alignment,
            editions.text.as_ref().and_then(|t| t.text.as_ref()),
        ) else {
            return Ok(Err(Refusal::Invalid("it isn't in both formats".to_owned())));
        };
        let place = match (audio, text) {
            (Some(audio), None) => Place {
                audio,
                text: index.place(map.to_text(audio)),
            },
            (None, Some(text)) => match index.offset(text) {
                Some(offset) => Place {
                    audio: map.to_audio(offset),
                    text: text.clone(),
                },
                None => {
                    return Ok(Err(Refusal::Invalid(
                        "that place isn't in the text".to_owned(),
                    )));
                }
            },
            _ => {
                return Ok(Err(Refusal::Invalid(
                    "give a place in the audio or the text".to_owned(),
                )));
            }
        };
        Ok(Ok((place, map.matched_by)))
    }

    /// Remembers that two places are the same, to match the ones around them by.
    pub fn add_place(&mut self, id: &str, place: &Place) -> Answer<()> {
        let tx = self.0.transaction()?;
        let editions = editions(&tx, id)?;
        let (Some(audio), Some(index)) = (
            &editions.audio,
            editions.text.as_ref().and_then(|t| t.text.as_ref()),
        ) else {
            return Ok(Err(Refusal::Invalid("it isn't in both formats".to_owned())));
        };
        let Some(offset) = index.offset(&place.text) else {
            return Ok(Err(Refusal::Invalid(
                "that place isn't in the text".to_owned(),
            )));
        };
        if !(0.0..=audio.duration).contains(&place.audio) {
            return Ok(Err(Refusal::Invalid(
                "that place isn't in the audio".to_owned(),
            )));
        }
        tx.execute(
            "INSERT INTO places (book, audio, offset) VALUES (?, ?, ?)",
            params![id, place.audio, offset],
        )?;
        tx.execute(
            "DELETE FROM places WHERE book = ?1 AND id NOT IN
                (SELECT id FROM places WHERE book = ?1 ORDER BY id DESC LIMIT ?2)",
            params![id, MOST_PLACES],
        )?;
        refresh(&tx, id)?;
        tx.commit()?;
        Ok(Ok(()))
    }

    pub fn clear_places(&mut self, id: &str) -> Result<()> {
        let tx = self.0.transaction()?;
        if tx.execute("DELETE FROM places WHERE book = ?", [id])? > 0 {
            refresh(&tx, id)?;
        }
        Ok(tx.commit()?)
    }

    // Progress

    pub fn progress(&self, id: &str, user: &str) -> Result<Option<Progress>> {
        progress_of(&self.0, id, user)
    }

    /// Books someone is in or has finished, the latest first.
    pub fn all_progress(&self, user: &str) -> Result<Vec<Progress>> {
        let mut query = self.0.prepare(
            "SELECT p.* FROM progress p JOIN books b ON b.id = p.book
             WHERE p.user = ? AND NOT p.cleared AND b.available ORDER BY p.at DESC",
        )?;
        let rows = query.query_map([user], |r| Ok((r.get::<_, String>("book")?, stored(r)?)))?;
        rows.map(|row| {
            let (book, stored) = row?;
            let editions = editions(&self.0, &book)?;
            Ok(view(&book, stored, &editions))
        })
        .collect()
    }

    /// How far someone is in each book they started.
    pub fn statuses(&self, user: &str) -> Result<Statuses> {
        let mut query = self.0.prepare(
            "SELECT book, finished IS NOT NULL, at FROM progress WHERE user = ? AND NOT cleared",
        )?;
        let rows = query.query_map([user], |r| {
            let status = if r.get(1)? {
                ReadingStatus::Finished
            } else {
                ReadingStatus::Reading
            };
            Ok((r.get(0)?, (status, time(r.get(2)?))))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Takes a place from a device, unless the reader was elsewhere since.
    pub fn set_progress(
        &mut self,
        id: &str,
        user: &str,
        device: &str,
        update: &ProgressUpdate,
        now: Timestamp,
    ) -> Answer<ProgressResult> {
        let tx = self.0.transaction()?;
        let editions = editions(&tx, id)?;
        if editions.audio.is_none() && editions.text.is_none() {
            return Ok(Err(Refusal::NotFound));
        }
        let invalid = |problem: &str| Ok(Err(Refusal::Invalid(problem.to_owned())));
        if update.text.as_ref().is_some_and(TextPlace::is_too_long) {
            return invalid("that place's href or locator is too long");
        }
        // A clock that's ahead would win over every other device until then.
        let at = update.at.unwrap_or(now).min(now).as_millisecond();
        let (format, fraction, at_end) = match (update.audio, &update.text, &editions) {
            (
                Some(seconds),
                None,
                Editions {
                    audio: Some(audio), ..
                },
            ) => {
                if !seconds.is_finite() || seconds < 0.0 {
                    return invalid("that place isn't in the audio");
                }
                let end = audio.duration;
                (
                    Format::Audio,
                    (seconds / end).min(1.0),
                    seconds >= end - CREDITS.min(end * 0.02),
                )
            }
            (
                None,
                Some(place),
                Editions {
                    text: Some(text), ..
                },
            ) => match &text.text {
                Some(index) => {
                    let Some(offset) = index.offset(place) else {
                        return invalid("that place isn't in the text");
                    };
                    #[allow(clippy::cast_precision_loss)]
                    let fraction = offset / index.length.max(1) as f64;
                    // The story can end well before the file does.
                    let heard = editions.alignment.as_ref().zip(editions.audio.as_ref());
                    let over = heard.is_some_and(|(map, audio)| {
                        map.matched_by == MatchedBy::Chapters
                            && map.to_audio(offset) >= audio.duration
                    });
                    (Format::Text, fraction, over || fraction >= 0.995)
                }
                None => match place.total {
                    Some(total) if (0.0..=1.0).contains(&total) => {
                        (Format::Text, total, total >= 0.995)
                    }
                    _ => return invalid("this ebook's places are a `total` from 0 to 1"),
                },
            },
            (Some(_), None, _) => return invalid("it isn't an audiobook"),
            (None, Some(_), _) => return invalid("it isn't an ebook"),
            _ => return invalid("give a place in the audio or the text"),
        };

        let before = tx
            .query_row(
                "SELECT * FROM progress WHERE user = ? AND book = ?",
                [user, id],
                stored,
            )
            .optional()?;
        if let Some(before) = before.as_ref().filter(|b| b.at > at) {
            if before.cleared {
                return invalid("its progress was deleted since");
            }
            let progress = progress_of(&tx, id, user)?.context("it was just there")?;
            return Ok(Ok(ProgressResult {
                accepted: false,
                progress,
            }));
        }
        let reading = before.as_ref().filter(|b| !b.cleared);
        if let Some(before) = reading
            && left(before, format, update, device, at)
        {
            tx.execute(
                "INSERT INTO history (user, book, at, device, audio, text) VALUES (?, ?, ?, ?, ?, ?)",
                params![
                    user,
                    id,
                    before.at,
                    before.device,
                    before.audio,
                    before.text.as_ref().map(text).transpose()?,
                ],
            )?;
            tx.execute(
                "DELETE FROM history WHERE user = ?1 AND book = ?2 AND id NOT IN
                    (SELECT id FROM history WHERE user = ?1 AND book = ?2
                     ORDER BY at DESC, id DESC LIMIT ?3)",
                params![user, id, HISTORY],
            )?;
        }
        let finished = match (update.finished, reading.and_then(|b| b.finished)) {
            (Some(false), _) => None,
            (_, Some(finished)) => Some(finished),
            (Some(true), None) => Some(at),
            (None, None) => at_end.then_some(at),
        };
        tx.execute(
            "INSERT OR REPLACE INTO progress
                (user, book, format, audio, text, fraction, started, finished, at, device, seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                user,
                id,
                format.name(),
                // Lengths are rounded differently by different players.
                update
                    .audio
                    .zip(editions.audio.as_ref())
                    .map(|(at, audio)| at.min(audio.duration)),
                update.text.as_ref().map(text).transpose()?,
                fraction,
                reading.map_or(at, |b| b.started),
                finished,
                at,
                device,
                next_seq(&tx)?,
            ],
        )?;
        let progress = progress_of(&tx, id, user)?.context("it was just stored")?;
        tx.commit()?;
        Ok(Ok(ProgressResult {
            accepted: true,
            progress,
        }))
    }

    /// Forgets where someone is. Updates from before that are ignored.
    pub fn clear_progress(&mut self, id: &str, user: &str, now: Timestamp) -> Result<()> {
        let tx = self.0.transaction()?;
        let seq = next_seq(&tx)?;
        let cleared = tx.execute(
            "UPDATE progress SET cleared = 1, at = ?, seq = ?
             WHERE user = ? AND book = ? AND NOT cleared",
            params![now.as_millisecond(), seq, user, id],
        )?;
        tx.execute(
            "DELETE FROM history WHERE user = ? AND book = ?",
            [user, id],
        )?;
        if cleared > 0 {
            tx.commit()?;
        }
        Ok(())
    }

    pub fn history(&self, id: &str, user: &str) -> Result<Vec<PastPlace>> {
        let mut query = self.0.prepare(
            "SELECT at, device, audio, text FROM history WHERE user = ? AND book = ?
             ORDER BY at DESC, id DESC",
        )?;
        let rows = query.query_map([user, id], |r| {
            Ok(PastPlace {
                at: time(r.get(0)?),
                device: r.get(1)?,
                audio: r.get(2)?,
                text: json_or_null(r, "text")?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// What's new to someone since a change, a page at a time.
    pub fn changes(&self, user: &str, since: i64) -> Result<Changes> {
        let last: Option<i64> = self
            .0
            .query_row(
                "SELECT seq FROM (SELECT seq FROM books UNION ALL SELECT seq FROM removed
                    UNION ALL SELECT seq FROM progress WHERE user = ?1
                    UNION ALL SELECT seq FROM annotations WHERE user = ?1
                    UNION ALL SELECT seq FROM collections)
                 WHERE seq > ?2 ORDER BY seq LIMIT 1 OFFSET ?3",
                params![user, since, PAGE - 1],
                |r| r.get(0),
            )
            .optional()?;
        let newest = self.seq()?;
        // Also below `since`, if the database was restored from a backup.
        let next = last.unwrap_or(newest);
        let mut books = self.0.prepare(&format!(
            "{SUMMARY} WHERE b.available AND b.seq > ? AND b.seq <= ?"
        ))?;
        let books = books
            .query_map([since, next], summary)?
            .collect::<Result<_, _>>()?;
        let mut removed = self.0.prepare(
            "SELECT id FROM books WHERE NOT available AND seq > ?1 AND seq <= ?2
             UNION ALL SELECT book FROM removed WHERE seq > ?1 AND seq <= ?2",
        )?;
        let removed = removed
            .query_map([since, next], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut query = self.0.prepare(
            "SELECT * FROM progress WHERE user = ? AND seq > ? AND seq <= ? ORDER BY seq",
        )?;
        let rows = query.query_map(params![user, since, next], |r| {
            Ok((r.get::<_, String>("book")?, stored(r)?))
        })?;
        let (mut progress, mut cleared) = (Vec::new(), Vec::new());
        for row in rows {
            let (book, stored) = row?;
            if stored.cleared {
                cleared.push(book);
            } else {
                let editions = editions(&self.0, &book)?;
                progress.push(view(&book, stored, &editions));
            }
        }
        let (annotations, removed_annotations) = self.annotations_since(user, since, next)?;
        let (collections, removed_collections) = self.collections_since(user, since, next)?;
        Ok(Changes {
            books,
            removed,
            progress,
            cleared,
            annotations,
            removed_annotations,
            collections,
            removed_collections,
            next,
            more: last.is_some_and(|l| l < newest),
        })
    }

    // Devices

    pub fn add_device(&self, user: &str, name: &str, token: &str, now: Timestamp) -> Result<()> {
        self.0.execute(
            "INSERT INTO devices (user, name, token, created) VALUES (?, ?, ?, ?)",
            params![user, name, token, now.as_millisecond()],
        )?;
        Ok(())
    }

    /// Whose token this is, and the device's name.
    pub fn device(&self, token: &str, now: Timestamp) -> Result<Option<(String, String)>> {
        let found: Option<(i64, String, String, Option<i64>)> = self
            .0
            .query_row(
                "SELECT id, user, name, seen FROM devices WHERE token = ?",
                [token],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((id, user, name, seen)) = found else {
            return Ok(None);
        };
        let now = now.as_millisecond();
        // To the hour is enough, and saves a write with every request.
        if seen.is_none_or(|s| now - s > 60 * 60 * 1000) {
            self.0
                .execute("UPDATE devices SET seen = ? WHERE id = ?", [now, id])?;
        }
        Ok(Some((user, name)))
    }

    pub fn devices(&self) -> Result<Vec<Device>> {
        let mut query = self
            .0
            .prepare("SELECT id, name, user, created, seen FROM devices ORDER BY user, name, id")?;
        let rows = query.query_map([], |r| {
            Ok(Device {
                id: r.get(0)?,
                name: r.get(1)?,
                user: r.get(2)?,
                created: time(r.get(3)?),
                seen: r.get::<_, Option<i64>>(4)?.map(time),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn remove_device(&self, id: i64) -> Result<bool> {
        Ok(self.0.execute("DELETE FROM devices WHERE id = ?", [id])? > 0)
    }

    // For imports and organizing

    /// Where each book's files are.
    pub fn on_disk(&self) -> Result<Vec<OnDisk>> {
        let mut query = self.0.prepare(
            "SELECT e.book, b.details, e.library, e.path, e.format, e.scanned
             FROM editions e JOIN books b ON b.id = e.book WHERE NOT e.missing ORDER BY e.path",
        )?;
        let rows = query.query_map([], |r| {
            let scanned: Scanned = json(r, "scanned")?;
            Ok(OnDisk {
                book: r.get(0)?,
                details: json(r, "details")?,
                library: r.get(2)?,
                path: r.get::<_, String>(3)?.into(),
                format: format(&r.get::<_, String>(4)?),
                from_folders: scanned.from_folders,
                files: scanned.files.into_iter().map(|f| f.path).collect(),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Adds edits to fields that have none, where they differ from the files.
    pub fn suggest(&mut self, id: &str, details: &Details) -> Result<usize> {
        let (base, mut edits) =
            self.0
                .query_row("SELECT details, edits FROM books WHERE id = ?", [id], |r| {
                    Ok((json::<Details>(r, "details")?, json::<Edits>(r, "edits")?))
                })?;
        let mut new = details.beyond(&base);
        new.retain(|key, _| !edits.contains_key(key));
        let count = new.len();
        if count > 0 {
            edits.extend(new);
            self.edit(id, edits)?.map_err(|e| anyhow::anyhow!("{e}"))?;
        }
        Ok(count)
    }

    /// Whether someone is in a book already, and since when.
    pub fn last_at(&self, id: &str, user: &str) -> Result<Option<Timestamp>> {
        let at = self
            .0
            .query_row(
                "SELECT at FROM progress WHERE user = ? AND book = ?",
                [user, id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(at.map(time))
    }

    /// Sets when a book was started and finished, for progress from elsewhere.
    pub fn backdate(
        &mut self,
        id: &str,
        user: &str,
        started: Timestamp,
        finished: Option<Timestamp>,
    ) -> Result<()> {
        self.0.execute(
            "UPDATE progress SET started = ?, finished = ? WHERE user = ? AND book = ?",
            params![
                started.as_millisecond(),
                finished.map(Timestamp::as_millisecond),
                user,
                id
            ],
        )?;
        Ok(())
    }

    pub fn has_own_chapters(&self, id: &str) -> Result<bool> {
        Ok(self.0.query_row(
            "SELECT chapters IS NOT NULL FROM books WHERE id = ?",
            [id],
            |r| r.get(0),
        )?)
    }
}

pub enum CoverAt {
    /// One that was set, by its name in the covers folder.
    Set(String),
    /// An image, or a book with one in it.
    File(PathBuf),
}

/// One format of a book, and its files.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub struct OnDisk {
    pub book: String,
    pub details: Details,
    /// The details only its folders say.
    pub from_folders: Edits,
    pub library: String,
    pub path: PathBuf,
    pub format: Format,
    pub files: Vec<PathBuf>,
}

/// Whether an update leaves a place someone may want to go back to, rather than
/// just going on from it.
fn left(before: &Stored, format: Format, update: &ProgressUpdate, device: &str, at: i64) -> bool {
    #[allow(clippy::cast_precision_loss)]
    let passed = (at - before.at) as f64 / 1000.0;
    // Nobody listens faster than this.
    let jumped = before
        .audio
        .zip(update.audio)
        .is_some_and(|(from, to)| to < from - 60.0 || to > from + passed * 4.0 + 60.0);
    before.format != format || before.device != device || at - before.at > SITTING || jumped
}

fn kind(scanned: &Scanned) -> String {
    scanned
        .files
        .first()
        .map(|f| audio::extension(&f.path))
        .unwrap_or_default()
}

fn text_mime(kind: &str) -> &'static str {
    match kind {
        "epub" => "application/epub+zip",
        "pdf" => "application/pdf",
        "mobi" | "azw" => "application/x-mobipocket-ebook",
        "azw3" => "application/vnd.amazon.ebook",
        "fb2" => "application/x-fictionbook+xml",
        "cbz" => "application/vnd.comicbook+zip",
        "cbr" => "application/vnd.comicbook-rar",
        _ => "application/octet-stream",
    }
}

fn new_book(tx: &Transaction, details: &Details, now: i64) -> Result<String> {
    let id = Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO books (id, details, sort_title, available, added, seq) VALUES (?, ?, '', 1, ?, ?)",
        params![id, text(details)?, now, next_seq(tx)?],
    )?;
    Ok(id)
}

fn editions(db: &Connection, id: &str) -> Result<Editions> {
    let mut found = Editions {
        audio: None,
        text: None,
        alignment: None,
    };
    let mut query =
        db.prepare_cached("SELECT format, scanned FROM editions WHERE book = ? AND NOT missing")?;
    let rows = query.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, json::<Scanned>(r, "scanned")?))
    })?;
    for row in rows {
        let (name, scanned) = row?;
        match format(&name) {
            Format::Audio => found.audio = Some(scanned),
            Format::Text => found.text = Some(scanned),
        }
    }
    if found.audio.is_some() && found.text.is_some() {
        found.alignment = db
            .query_row("SELECT alignment FROM books WHERE id = ?", [id], |r| {
                json_or_null(r, "alignment")
            })
            .optional()?
            .flatten();
    }
    Ok(found)
}

/// Works out what follows from a book's files and edits, after any change.
fn refresh(tx: &Transaction, id: &str) -> Result<()> {
    let (edits, chapters, before) = tx.query_row(
        "SELECT edits, chapters, details FROM books WHERE id = ?",
        [id],
        |r| {
            Ok((
                json::<Edits>(r, "edits")?,
                json_or_null::<Vec<Chapter>>(r, "chapters")?,
                json::<Details>(r, "details")?,
            ))
        },
    )?;
    let editions = editions(tx, id)?;
    let available = editions.audio.is_some() || editions.text.is_some();
    let details = match (&editions.audio, &editions.text) {
        (Some(audio), Some(text)) => audio.details.clone().or(text.details.clone()),
        (Some(one), None) | (None, Some(one)) => one.details.clone(),
        // Kept as they were, to know the book by if its files come back.
        (None, None) => before,
    };
    // Edits were checked when they were made.
    let details = details.with(&edits).unwrap_or(details);
    let mut alignment = None;
    if let (Some(audio), Some(index)) = (
        &editions.audio,
        editions.text.as_ref().and_then(|t| t.text.as_ref()),
    ) {
        let mut query =
            tx.prepare_cached("SELECT audio, offset FROM places WHERE book = ? ORDER BY id")?;
        let places = query.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let places: Vec<(f64, f64)> = places.collect::<Result<_, _>>()?;
        let chapters = chapters.as_ref().unwrap_or(&audio.chapters);
        alignment = Alignment::new(audio.duration, chapters, index, &places);
    }
    tx.execute(
        "UPDATE books SET details = ?, sort_title = ?, alignment = ?, available = ?, seq = ? WHERE id = ?",
        params![
            text(&details)?,
            details.sort_title(),
            alignment.as_ref().map(text).transpose()?,
            available,
            next_seq(tx)?,
            id,
        ],
    )?;
    Ok(())
}

fn progress_of(db: &Connection, id: &str, user: &str) -> Result<Option<Progress>> {
    let row = db
        .query_row(
            "SELECT * FROM progress WHERE user = ? AND book = ? AND NOT cleared",
            [user, id],
            stored,
        )
        .optional()?;
    row.map(|stored| Ok(view(id, stored, &editions(db, id)?)))
        .transpose()
}

/// A place in the audio or the text, with the one in the other format worked out.
/// `fraction` is how far into the text it was, in case the file was replaced.
fn both_places(
    audio: Option<f64>,
    text: Option<TextPlace>,
    fraction: f64,
    editions: &Editions,
) -> (Option<f64>, Option<TextPlace>) {
    let index = editions.text.as_ref().and_then(|t| t.text.as_ref());
    let map = editions.alignment.as_ref();
    match (audio, text) {
        (Some(seconds), _) => {
            let text = map
                .zip(index)
                .map(|(map, index)| index.place(map.to_text(seconds)));
            (Some(seconds), text)
        }
        (None, Some(mut place)) => {
            let offset = index.and_then(|index| {
                let by_total = TextPlace {
                    total: Some(fraction),
                    ..TextPlace::default()
                };
                index.offset(&place).or_else(|| index.offset(&by_total))
            });
            if let Some((index, offset)) = index.zip(offset) {
                let locator = place.locator.take();
                place = TextPlace {
                    locator,
                    ..index.place(offset)
                };
            }
            (
                map.zip(offset).map(|(map, offset)| map.to_audio(offset)),
                Some(place),
            )
        }
        (None, None) => (None, None),
    }
}

/// Progress with the place in the other format worked out.
fn view(book: &str, stored: Stored, editions: &Editions) -> Progress {
    let (audio, text) = both_places(stored.audio, stored.text, stored.fraction, editions);
    Progress {
        book: book.to_owned(),
        format: stored.format,
        audio,
        text,
        fraction: stored.fraction,
        started: time(stored.started),
        finished: stored.finished.map(time),
        at: time(stored.at),
        device: stored.device,
        seq: stored.seq,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AnnotationKind, AnnotationUpdate, CollectionUpdate, Document, File, Heading, SessionUpdate,
        TextIndex,
    };
    use serde_json::json;

    fn add(db: &mut Db, book: Option<&str>, format: Format, title: &str) -> String {
        let path = format!(
            "/{title}.{}",
            if format == Format::Audio {
                "m4b"
            } else {
                "epub"
            }
        );
        let file = File {
            path: path.clone().into(),
            name: title.into(),
            size: 1,
            start: 0.0,
            duration: 0.0,
        };
        let mut scanned = Scanned {
            details: Details {
                title: title.into(),
                ..Details::default()
            },
            files: vec![file],
            ..Scanned::default()
        };
        let starts = [("Chapter 1", 0.0, 0), ("Chapter 2", 1000.0, 4000)];
        match format {
            Format::Audio => {
                scanned.duration = 4000.0;
                scanned.chapters = starts
                    .map(|(t, start, _)| Chapter {
                        title: t.into(),
                        start,
                    })
                    .into();
            }
            Format::Text => {
                scanned.text = Some(TextIndex {
                    documents: vec![
                        Document {
                            href: "one.xhtml".into(),
                            start: 0,
                            length: 4000,
                        },
                        Document {
                            href: "two.xhtml".into(),
                            start: 4000,
                            length: 6000,
                        },
                    ],
                    headings: starts
                        .map(|(t, _, start)| Heading {
                            title: t.into(),
                            depth: 0,
                            href: "x".into(),
                            start,
                        })
                        .into(),
                    length: 10_000,
                });
            }
        }
        let edition = Edition {
            library: "books".into(),
            path: path.into(),
            format,
            stamp: "s".into(),
            fingerprint: title.into(),
        };
        db.add_edition(book, &edition, &scanned).unwrap()
    }

    fn both() -> (Db, String) {
        let mut db = Db::in_memory().unwrap();
        let id = add(&mut db, None, Format::Audio, "Emma");
        add(&mut db, Some(&id), Format::Text, "Emma");
        (db, id)
    }

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(1_800_000_000 + second).unwrap()
    }

    fn heard(seconds: f64, when: i64) -> ProgressUpdate {
        ProgressUpdate {
            at: Some(at(when)),
            audio: Some(seconds),
            text: None,
            finished: None,
        }
    }

    fn set(db: &mut Db, id: &str, device: &str, update: &ProgressUpdate) -> ProgressResult {
        db.set_progress(id, "chris", device, update, at(100_000))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn a_place_in_one_format_is_a_place_in_the_other() {
        let (mut db, id) = both();
        let result = set(&mut db, &id, "phone", &heard(2500.0, 0));
        assert!(result.accepted);
        let text = result.progress.text.unwrap();
        assert_eq!(text.href.as_deref(), Some("two.xhtml"));
        assert_eq!(text.progression, Some(0.5));

        let place = TextPlace {
            href: Some("one.xhtml".into()),
            progression: Some(0.5),
            locator: Some(json!({"cfi": "x"})),
            ..TextPlace::default()
        };
        let update = ProgressUpdate {
            at: Some(at(10)),
            audio: None,
            text: Some(place),
            finished: None,
        };
        let progress = set(&mut db, &id, "tablet", &update).progress;
        assert_eq!(progress.audio, Some(500.0));
        assert_eq!(progress.format, Format::Text);
        assert_eq!(progress.text.unwrap().locator, Some(json!({"cfi": "x"})));
        // The place on the phone can be gone back to.
        assert_eq!(db.history(&id, "chris").unwrap()[0].audio, Some(2500.0));
    }

    #[test]
    fn the_latest_reading_wins_however_late_it_is_sent() {
        let (mut db, id) = both();
        set(&mut db, &id, "phone", &heard(1000.0, 100));
        let late = set(&mut db, &id, "car", &heard(50.0, 20));
        assert!(!late.accepted);
        assert_eq!(late.progress.audio, Some(1000.0));
        // A clock in the future counts as now.
        let ahead = set(&mut db, &id, "car", &heard(60.0, 9_999_999));
        assert_eq!(ahead.progress.at, at(100_000));
    }

    #[test]
    fn going_on_isnt_kept_but_jumps_are() {
        let (mut db, id) = both();
        for (seconds, when) in [
            (0.0, 0),
            (30.0, 30),
            (60.0, 60),
            (3000.0, 70),
            (3010.0, 80),
            (3020.0, 5000),
        ] {
            set(&mut db, &id, "phone", &heard(seconds, when));
        }
        let places: Vec<_> = db
            .history(&id, "chris")
            .unwrap()
            .iter()
            .map(|p| p.audio.unwrap())
            .collect();
        assert_eq!(places, [3010.0, 60.0]);
    }

    #[test]
    fn books_finish_at_the_end_and_stay_finished() {
        let (mut db, id) = both();
        assert!(
            set(&mut db, &id, "phone", &heard(3000.0, 0))
                .progress
                .finished
                .is_none()
        );
        assert_eq!(
            set(&mut db, &id, "phone", &heard(3980.0, 10))
                .progress
                .finished,
            Some(at(10))
        );
        assert!(
            set(&mut db, &id, "phone", &heard(5.0, 20))
                .progress
                .finished
                .is_some()
        );
        let again = ProgressUpdate {
            finished: Some(false),
            ..heard(5.0, 30)
        };
        assert!(
            set(&mut db, &id, "phone", &again)
                .progress
                .finished
                .is_none()
        );
    }

    #[test]
    fn deleted_progress_stays_deleted() {
        let (mut db, id) = both();
        set(&mut db, &id, "phone", &heard(10.0, 0));
        let before = db.seq().unwrap();
        db.clear_progress(&id, "chris", at(50)).unwrap();
        assert!(db.progress(&id, "chris").unwrap().is_none());
        assert_eq!(
            db.changes("chris", before).unwrap().cleared,
            std::slice::from_ref(&id)
        );
        let stale = db
            .set_progress(&id, "chris", "car", &heard(9.0, 40), at(60))
            .unwrap();
        assert!(stale.is_err());
        assert!(set(&mut db, &id, "phone", &heard(1.0, 60)).accepted);
    }

    #[test]
    fn nobody_is_past_the_end() {
        let (mut db, id) = both();
        let end = db.book(&id, "").unwrap().unwrap().audio.unwrap().duration;
        let result = set(&mut db, &id, "phone", &heard(end + 0.5, 1));
        assert_eq!(result.progress.audio, Some(end));
        assert!(result.progress.finished.is_some());
    }

    #[test]
    fn wrong_places_are_refused() {
        let (mut db, id) = both();
        let audio_only = add(&mut db, None, Format::Audio, "Other");
        let text = |href: &str| {
            Some(TextPlace {
                href: Some(href.into()),
                ..TextPlace::default()
            })
        };
        let none = ProgressUpdate {
            at: None,
            audio: None,
            text: None,
            finished: None,
        };
        for (book, update) in [
            (&id, heard(-1.0, 0)),
            (&id, none.clone()),
            (
                &id,
                ProgressUpdate {
                    text: text("nope.xhtml"),
                    ..none.clone()
                },
            ),
            (
                &audio_only,
                ProgressUpdate {
                    text: text("one.xhtml"),
                    ..none.clone()
                },
            ),
        ] {
            let answer = db
                .set_progress(book, "chris", "phone", &update, at(0))
                .unwrap();
            assert!(matches!(answer, Err(Refusal::Invalid(_))), "{update:?}");
        }
        let answer = db
            .set_progress("nope", "chris", "phone", &heard(1.0, 0), at(0))
            .unwrap();
        assert_eq!(answer.unwrap_err(), Refusal::NotFound);
    }

    #[test]
    fn changes_are_only_ones_own() {
        let (mut db, id) = both();
        let start = db.changes("chris", 0).unwrap();
        assert_eq!((start.books.len(), start.more), (1, false));
        set(&mut db, &id, "phone", &heard(10.0, 0));
        assert_eq!(db.changes("chris", start.next).unwrap().progress.len(), 1);
        let hers = db.changes("anna", start.next).unwrap();
        assert!(hers.progress.is_empty() && hers.books.is_empty());
        assert!(db.changes("chris", hers.next).unwrap().progress.is_empty());
    }

    #[test]
    fn changes_come_in_pages() {
        let mut db = Db::in_memory().unwrap();
        for i in 0..=PAGE {
            add(&mut db, None, Format::Audio, &format!("Book {i}"));
        }
        let first = db.changes("chris", 0).unwrap();
        assert!(first.more);
        let rest = db.changes("chris", first.next).unwrap();
        assert!(!rest.more);
        assert_eq!(
            first.books.len() + rest.books.len(),
            usize::try_from(PAGE).unwrap() + 1
        );
    }

    #[test]
    fn missing_files_hide_a_book_and_keep_its_progress() {
        let (mut db, id) = both();
        set(&mut db, &id, "phone", &heard(10.0, 0));
        let editions: Vec<i64> = db.known().unwrap().iter().map(|k| k.id).collect();
        let before = db.seq().unwrap();
        for edition in &editions {
            db.set_missing(*edition, true).unwrap();
        }
        assert!(db.book(&id, "chris").unwrap().is_none());
        assert_eq!(
            db.changes("chris", before).unwrap().removed,
            std::slice::from_ref(&id)
        );
        db.set_missing(editions[0], false).unwrap();
        let book = db.book(&id, "chris").unwrap().unwrap();
        assert_eq!(book.progress.unwrap().audio, Some(10.0));
        assert!(book.text.is_none() && book.matched_by.is_none());
    }

    #[test]
    fn books_are_merged_and_split_with_their_progress() {
        let mut db = Db::in_memory().unwrap();
        let audio = add(&mut db, None, Format::Audio, "Emma");
        let text = add(&mut db, None, Format::Text, "Emma, a Novel");
        set(&mut db, &audio, "phone", &heard(10.0, 0));
        let read = TextPlace {
            total: Some(0.5),
            ..TextPlace::default()
        };
        let read = ProgressUpdate {
            at: Some(at(50)),
            audio: None,
            text: Some(read),
            finished: None,
        };
        set(&mut db, &text, "tablet", &read);
        db.merge(&audio, &text).unwrap().unwrap();
        let book = db.book(&audio, "chris").unwrap().unwrap();
        assert_eq!(book.matched_by, Some(MatchedBy::Chapters));
        assert_eq!(book.progress.unwrap().format, Format::Text);
        assert!(db.book(&text, "chris").unwrap().is_none());
        assert!(db.changes("chris", 0).unwrap().removed.contains(&text));
        assert!(db.merge(&audio, &audio).unwrap().is_err());

        let split = db.split(&audio).unwrap().unwrap();
        assert!(db.progress(&audio, "chris").unwrap().is_none());
        assert!(db.progress(&split, "chris").unwrap().is_some());
        assert!(db.split(&audio).unwrap().is_err());
    }

    #[test]
    fn edits_outlast_the_files() {
        let (mut db, id) = both();
        let edits = |v: serde_json::Value| v.as_object().unwrap().clone();
        db.edit(&id, edits(json!({"title": "Emma!", "year": 1815})))
            .unwrap()
            .unwrap();
        for bad in [
            json!({"tilte": null}),
            json!({"title": ""}),
            json!({"year": "x"}),
        ] {
            assert!(db.edit(&id, edits(bad)).unwrap().is_err());
        }
        let found = Details {
            title: "Emma?".into(),
            publisher: Some("P".into()),
            ..Details::default()
        };
        assert_eq!(db.suggest(&id, &found).unwrap(), 1);
        let book = db.book(&id, "chris").unwrap().unwrap();
        assert_eq!(
            (book.details.title.as_str(), book.details.year),
            ("Emma!", Some(1815))
        );
        db.edit(&id, edits(json!({"title": null})))
            .unwrap()
            .unwrap();
        assert_eq!(
            db.book(&id, "chris").unwrap().unwrap().details.title,
            "Emma"
        );
    }

    fn mark(book: &str, when: i64) -> AnnotationUpdate {
        AnnotationUpdate {
            book: book.into(),
            audio: Some(500.0),
            changed: Some(at(when)),
            ..AnnotationUpdate::default()
        }
    }

    #[test]
    fn annotations_are_in_both_formats_and_in_order() {
        let (mut db, id) = both();
        let place = |progression| {
            Some(TextPlace {
                href: Some("one.xhtml".into()),
                progression: Some(progression),
                ..TextPlace::default()
            })
        };
        db.set_annotation("chris", "a", &mark(&id, 0), at(0))
            .unwrap()
            .unwrap();
        let highlight = AnnotationUpdate {
            kind: AnnotationKind::Highlight,
            audio: None,
            text: place(0.25),
            end_text: place(0.3),
            quote: Some("Words.".into()),
            ..mark(&id, 1)
        };
        db.set_annotation("chris", "b", &highlight, at(1))
            .unwrap()
            .unwrap();
        let all = db.annotations("chris", Some(&id)).unwrap();
        assert_eq!(
            (all[0].id.as_str(), all[0].audio, all[0].end_audio),
            ("b", Some(250.0), Some(300.0))
        );
        assert_eq!(all[1].text.as_ref().unwrap().progression, Some(0.5));
        assert!(db.annotations("anna", None).unwrap().is_empty());

        for bad in [
            AnnotationUpdate {
                audio: Some(9999.0),
                ..mark(&id, 2)
            },
            AnnotationUpdate {
                audio: None,
                ..mark(&id, 2)
            },
            AnnotationUpdate {
                end_audio: Some(600.0),
                ..mark(&id, 2)
            },
            AnnotationUpdate {
                kind: AnnotationKind::Highlight,
                ..mark(&id, 2)
            },
            AnnotationUpdate {
                kind: AnnotationKind::Highlight,
                end_audio: Some(1.0),
                ..mark(&id, 2)
            },
            AnnotationUpdate {
                note: Some("x".repeat(20_001)),
                ..mark(&id, 2)
            },
        ] {
            assert!(
                matches!(
                    db.set_annotation("chris", "c", &bad, at(2)).unwrap(),
                    Err(Refusal::Invalid(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn the_latest_change_to_an_annotation_wins() {
        let (mut db, id) = both();
        let note = |text: &str, when| AnnotationUpdate {
            note: Some(text.into()),
            ..mark(&id, when)
        };
        db.set_annotation("chris", "a", &note("new", 10), at(10))
            .unwrap()
            .unwrap();
        let late = db
            .set_annotation("chris", "a", &note("old", 5), at(20))
            .unwrap()
            .unwrap();
        assert!(!late.accepted);
        assert_eq!(late.annotation.note.as_deref(), Some("new"));
        let before = db.seq().unwrap();
        // Deleted before it was changed: it stays.
        db.delete_annotation("chris", "a", at(9)).unwrap();
        assert_eq!(db.annotations("chris", None).unwrap().len(), 1);
        db.delete_annotation("chris", "a", at(30)).unwrap();
        assert_eq!(
            db.changes("chris", before).unwrap().removed_annotations,
            ["a"]
        );
        assert!(
            db.changes("anna", before)
                .unwrap()
                .removed_annotations
                .is_empty()
        );
        assert_eq!(
            db.set_annotation("chris", "a", &note("x", 30), at(40))
                .unwrap()
                .unwrap_err(),
            Refusal::Gone
        );
    }

    #[test]
    fn collections_are_shared_and_taken_back() {
        let (mut db, id) = both();
        let list = |shared, when| CollectionUpdate {
            name: "Gothic".into(),
            shared,
            books: vec![id.clone(), id.clone()],
            changed: Some(at(when)),
            ..CollectionUpdate::default()
        };
        let set = |db: &mut Db, user: &str, admin, shared, when| {
            db.set_collection(user, admin, "c", &list(shared, when), at(100))
                .unwrap()
                .map(|r| r.accepted)
        };
        assert_eq!(set(&mut db, "anna", false, false, 0), Ok(true));
        assert_eq!(
            db.collections("anna").unwrap()[0].books,
            std::slice::from_ref(&id)
        );
        // Not even an admin sees a private one.
        assert!(db.collections("chris").unwrap().is_empty());
        assert_eq!(set(&mut db, "chris", true, true, 1), Err(Refusal::NotFound));

        assert_eq!(set(&mut db, "anna", false, true, 2), Ok(true));
        assert_eq!(set(&mut db, "sam", false, true, 3), Err(Refusal::Forbidden));
        assert_eq!(set(&mut db, "chris", true, true, 4), Ok(true));
        assert_eq!(db.collection("sam", "c").unwrap().unwrap().1.len(), 1);
        assert_eq!(db.collections("sam").unwrap()[0].owner, "anna");
        assert_eq!(set(&mut db, "anna", false, true, 3), Ok(false));

        let before = db.seq().unwrap();
        assert_eq!(set(&mut db, "anna", false, false, 5), Ok(true));
        assert_eq!(
            db.changes("sam", before).unwrap().removed_collections,
            ["c"]
        );
        assert_eq!(db.changes("anna", before).unwrap().collections.len(), 1);
        assert_eq!(
            db.delete_collection("sam", false, "c", at(9)).unwrap(),
            Err(Refusal::NotFound)
        );
        db.delete_collection("anna", false, "c", at(9))
            .unwrap()
            .unwrap();
        assert!(db.collections("anna").unwrap().is_empty());
        let unknown = CollectionUpdate {
            books: vec!["x".into()],
            ..list(false, 1)
        };
        assert!(
            db.set_collection("anna", false, "d", &unknown, at(1))
                .unwrap()
                .is_err()
        );
    }

    #[test]
    fn time_is_added_up_by_day_and_book() {
        let (mut db, id) = both();
        let session = |format, start: &str, minutes: i64| SessionUpdate {
            book: id.clone(),
            format,
            started: start.parse().unwrap(),
            ended: start.parse::<Timestamp>().unwrap() + jiff::SignedDuration::from_mins(minutes),
            seconds: 60.0 * f64::from(i32::try_from(minutes).unwrap()),
        };
        let now = "2027-01-02T12:00:00Z".parse().unwrap();
        let mut put = |key: &str, update: &SessionUpdate| {
            db.set_session("chris", "phone", key, update, now).unwrap()
        };
        // The evening before in New York.
        put("a", &session(Format::Audio, "2027-01-01T02:00:00Z", 10)).unwrap();
        put("b", &session(Format::Text, "2027-01-01T20:00:00Z", 5)).unwrap();
        put("b", &session(Format::Text, "2027-01-01T20:00:00Z", 20)).unwrap();
        // Sent late, from before it grew.
        put("b", &session(Format::Text, "2027-01-01T20:00:00Z", 15)).unwrap();
        let fast = SessionUpdate {
            seconds: 9999.0,
            ..session(Format::Audio, "2027-01-01T20:00:00Z", 5)
        };
        assert!(put("c", &fast).is_err());
        assert!(put("c", &session(Format::Audio, "2027-01-03T20:00:00Z", 5)).is_err());

        let zone = jiff::tz::TimeZone::get("America/New_York").unwrap();
        let all = db.stats("chris", None, None, &zone, now).unwrap();
        assert_eq!(
            (all.listening, all.reading, all.sessions, all.streak),
            (600.0, 1200.0, 2, 2)
        );
        let days: Vec<_> = all.days.iter().map(|d| d.date.as_str()).collect();
        assert_eq!(days, ["2026-12-31", "2027-01-01"]);
        assert_eq!((all.books[0].title.as_str(), all.books.len()), ("Emma", 1));
        let day = Some(jiff::civil::date(2027, 1, 1));
        assert_eq!(
            db.stats("chris", day, day, &zone, now).unwrap().listening,
            0.0
        );
        assert_eq!(
            db.stats("anna", None, None, &zone, now).unwrap().sessions,
            0
        );
        assert_eq!(db.sessions("chris", Some(&id), None).unwrap()[0].id, "b");
        assert!(
            db.delete_session("chris", "b").unwrap() && !db.delete_session("anna", "a").unwrap()
        );
    }

    #[test]
    fn what_someone_made_follows_merged_and_split_books() {
        let mut db = Db::in_memory().unwrap();
        let audio = add(&mut db, None, Format::Audio, "Emma");
        let text = add(&mut db, None, Format::Text, "Emma, a Novel");
        let in_text = AnnotationUpdate {
            audio: None,
            text: Some(TextPlace {
                total: Some(0.1),
                ..TextPlace::default()
            }),
            ..mark(&text, 0)
        };
        db.set_annotation("chris", "a", &in_text, at(0))
            .unwrap()
            .unwrap();
        db.set_annotation("chris", "b", &mark(&audio, 0), at(0))
            .unwrap()
            .unwrap();
        let list = CollectionUpdate {
            name: "L".into(),
            books: vec![text.clone(), audio.clone()],
            ..CollectionUpdate::default()
        };
        db.set_collection("chris", true, "c", &list, at(0))
            .unwrap()
            .unwrap();
        db.merge(&audio, &text).unwrap().unwrap();
        assert_eq!(db.annotations("chris", Some(&audio)).unwrap().len(), 2);
        assert_eq!(
            db.collections("chris").unwrap()[0].books,
            std::slice::from_ref(&audio)
        );
        let new = db.split(&audio).unwrap().unwrap();
        assert_eq!(db.annotations("chris", Some(&new)).unwrap()[0].id, "a");
        assert_eq!(db.annotations("chris", Some(&audio)).unwrap()[0].id, "b");
    }

    #[test]
    fn places_matched_by_hand_are_used() {
        let (mut db, id) = both();
        let text = TextPlace {
            href: Some("one.xhtml".into()),
            progression: Some(0.25),
            ..TextPlace::default()
        };
        db.add_place(&id, &Place { audio: 500.0, text })
            .unwrap()
            .unwrap();
        let (place, _) = db.convert(&id, Some(500.0), None).unwrap().unwrap();
        assert_eq!(place.text.progression, Some(0.25));
        db.clear_places(&id).unwrap();
        let (place, by) = db.convert(&id, Some(500.0), None).unwrap().unwrap();
        assert_eq!(
            (place.text.progression, by),
            (Some(0.5), MatchedBy::Chapters)
        );
    }
}
