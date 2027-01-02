// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Reads Audiobookshelf's database, for `pbp import-audiobookshelf`.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags, Row, config::DbConfig};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::{
    details::{isbn, plain_text, year},
    import::{ImportBook, ImportBookmark, ImportCollection, ImportProgress, ImportSession},
    model::{Chapter, Details, Series},
};

#[derive(Debug)]
pub struct Library {
    pub books: Vec<ImportBook>,
    /// The cover of each book, if it has one.
    pub covers: Vec<Option<PathBuf>>,
    /// Everyone with something to take, and how many books they have progress in.
    pub users: BTreeMap<String, usize>,
    pub collections: Vec<ImportCollection>,
}

/// A copy to read, so nothing is left behind in Audiobookshelf's folder.
struct Copy(PathBuf);

impl Copy {
    fn of(database: &Path) -> Result<Copy> {
        let folder = std::env::temp_dir().join(format!("play-by-play-{}", uuid::Uuid::new_v4()));
        fs::DirBuilder::new().mode(0o700).create(&folder)?;
        let copy = Copy(folder);
        fs::copy(database, copy.0.join("db"))
            .with_context(|| format!("reading {}", database.display()))?;
        // Changes that aren't in the database itself yet.
        let mut log = database.as_os_str().to_owned();
        log.push("-wal");
        if Path::new(&log).exists() {
            fs::copy(log, copy.0.join("db-wal"))?;
        }
        Ok(copy)
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn list(row: &Row, column: &str) -> rusqlite::Result<Vec<Value>> {
    let text: Option<String> = row.get(column)?;
    Ok(text
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default())
}

fn texts(row: &Row, column: &str) -> rusqlite::Result<Vec<String>> {
    let all = list(row, column)?;
    Ok(all
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect())
}

/// `2026-12-01 10:00:00.123 +00:00`
fn time(text: &str) -> Option<Timestamp> {
    Timestamp::strptime("%Y-%m-%d %H:%M:%S%.f %:z", text)
        .ok()
        .or_else(|| text.parse().ok())
}

fn details(row: &Row) -> rusqlite::Result<Details> {
    let text = |column| -> rusqlite::Result<Option<String>> {
        let text: Option<String> = row.get(column)?;
        Ok(text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()))
    };
    Ok(Details {
        title: text("title")?.unwrap_or_default(),
        subtitle: text("subtitle")?,
        authors: Vec::new(),
        narrators: texts(row, "narrators")?,
        series: Vec::new(),
        description: text("description")?.and_then(|d| plain_text(&d)),
        publisher: text("publisher")?,
        year: text("publishedYear")?.and_then(|y| year(&y)),
        language: text("language")?,
        genres: texts(row, "genres")?,
        isbn: text("isbn")?.and_then(|i| isbn(&i)),
        asin: text("asin")?,
    })
}

pub fn read(database: &Path) -> Result<Library> {
    let copy = Copy::of(database)?;
    let db = Connection::open_with_flags(copy.0.join("db"), OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    // `pbp` is root, and the database another service's: nothing in its schema gets to
    // run anything.
    for (setting, on) in [
        (DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true),
        (DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false),
        (DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false),
        (DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false),
    ] {
        db.set_db_config(setting, on)?;
    }
    let check: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if check != "ok" {
        bail!("the copy of the database is damaged: stop Audiobookshelf and try again");
    }
    let mut library = Library {
        books: Vec::new(),
        covers: Vec::new(),
        users: BTreeMap::new(),
        collections: Vec::new(),
    };

    let mut items = db
        .prepare(
            "SELECT li.path, li.id AS item, b.* FROM libraryItems li JOIN books b ON b.id = li.mediaId
         WHERE li.mediaType = 'book' ORDER BY li.path",
        )
        .context("that isn't a database of Audiobookshelf 2.3 or newer")?;
    let mut authors = db.prepare(
        "SELECT a.name FROM bookAuthors ba JOIN authors a ON a.id = ba.authorId
         WHERE ba.bookId = ? ORDER BY ba.createdAt, ba.rowid",
    )?;
    let mut series = db.prepare(
        "SELECT s.name, bs.sequence FROM bookSeries bs JOIN series s ON s.id = bs.seriesId
         WHERE bs.bookId = ? ORDER BY bs.createdAt, bs.rowid",
    )?;
    let mut progress = db.prepare(
        "SELECT u.username, mp.* FROM mediaProgresses mp JOIN users u ON u.id = mp.userId
         WHERE mp.mediaItemId = ? AND mp.mediaItemType = 'book'",
    )?;
    let mut sessions = db.prepare(
        "SELECT u.username, ps.* FROM playbackSessions ps JOIN users u ON u.id = ps.userId
         WHERE ps.mediaItemId = ? AND ps.mediaItemType = 'book' AND ps.timeListening > 0",
    )?;
    // Where each book is in the list, by its two ids.
    let (mut by_book, mut by_item) = (HashMap::new(), HashMap::new());
    let mut rows = items.query([])?;
    while let Some(row) = rows.next()? {
        let id: String = row.get("id")?;
        let mut book = ImportBook {
            path: row.get("path")?,
            details: details(row)?,
            ..ImportBook::default()
        };
        book.details.authors = authors
            .query_map([&id], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let found = series.query_map([&id], |r| {
            let number: Option<String> = r.get(1)?;
            Ok(Series {
                name: r.get(0)?,
                number: number.filter(|n| !n.is_empty()),
            })
        })?;
        book.details.series = found.collect::<Result<_, _>>()?;
        let chapters = list(row, "chapters")?;
        book.chapters = chapters
            .iter()
            .filter_map(|c| {
                let title = c["title"].as_str().unwrap_or_default().to_owned();
                Some(Chapter {
                    title,
                    start: c["start"].as_f64()?,
                })
            })
            .collect();
        let length: f64 = row.get::<_, Option<f64>>("duration")?.unwrap_or(0.0);
        let mut places = progress.query([&id])?;
        while let Some(place) = places.next()? {
            let user: String = place.get("username")?;
            let at = |column| -> rusqlite::Result<Option<Timestamp>> {
                let text: Option<String> = place.get(column)?;
                Ok(text.as_deref().and_then(time))
            };
            let Some(updated) = at("updatedAt")? else {
                continue;
            };
            let done: bool = place.get::<_, Option<bool>>("isFinished")?.unwrap_or(false);
            let heard: f64 = place.get::<_, Option<f64>>("currentTime")?.unwrap_or(0.0);
            let read: f64 = place.get::<_, Option<f64>>("ebookProgress")?.unwrap_or(0.0);
            // Marked as finished without getting there counts as the end.
            let (audio, text) = match (heard > 0.0, read > 0.0) {
                (true, _) => (Some(heard), None),
                (false, true) => (None, Some(read.min(1.0))),
                (false, false) if !done => continue,
                (false, false) if length > 0.0 => (Some(length), None),
                (false, false) => (None, Some(1.0)),
            };
            *library.users.entry(user.clone()).or_default() += 1;
            book.progress.push(ImportProgress {
                user,
                audio,
                text,
                started: at("createdAt")?.unwrap_or(updated),
                finished: if done {
                    at("finishedAt")?.or(Some(updated))
                } else {
                    None
                },
                at: updated,
            });
        }
        let mut played = sessions.query([&id])?;
        while let Some(session) = played.next()? {
            let at = |column| -> rusqlite::Result<Option<Timestamp>> {
                let text: Option<String> = session.get(column)?;
                Ok(text.as_deref().and_then(time))
            };
            let Some(started) = at("createdAt")? else {
                continue;
            };
            let user: String = session.get("username")?;
            library.users.entry(user.clone()).or_default();
            book.sessions.push(ImportSession {
                id: session.get("id")?,
                user,
                started,
                ended: at("updatedAt")?.unwrap_or(started).max(started),
                seconds: session.get("timeListening")?,
            });
        }
        by_book.insert(id, library.books.len());
        by_item.insert(row.get::<_, String>("item")?, library.books.len());
        library
            .covers
            .push(row.get::<_, Option<String>>("coverPath")?.map(Into::into));
        library.books.push(book);
    }
    let mut users = db.prepare("SELECT username, bookmarks FROM users")?;
    let mut rows = users.query([])?;
    while let Some(row) = rows.next()? {
        let user: String = row.get("username")?;
        for bookmark in list(row, "bookmarks")? {
            let item = bookmark["libraryItemId"].as_str().unwrap_or_default();
            // Podcasts have them too.
            let (Some(at), Some(audio)) = (by_item.get(item), bookmark["time"].as_f64()) else {
                continue;
            };
            let created = bookmark["createdAt"].as_i64();
            let created = created.and_then(|c| Timestamp::from_millisecond(c).ok());
            library.users.entry(user.clone()).or_default();
            library.books[*at].bookmarks.push(ImportBookmark {
                id: id_for(&format!("{user} {item} {audio}")),
                user: user.clone(),
                audio,
                note: bookmark["title"].as_str().unwrap_or_default().to_owned(),
                created: created.unwrap_or_default(),
            });
        }
    }
    let lists = [
        "SELECT c.id, c.name, c.description, c.updatedAt, NULL AS username, cb.bookId AS book
         FROM collections c JOIN collectionBooks cb ON cb.collectionId = c.id
         ORDER BY c.id, cb.\"order\"",
        "SELECT p.id, p.name, p.description, p.updatedAt, u.username, pm.mediaItemId AS book
         FROM playlists p JOIN playlistMediaItems pm ON pm.playlistId = p.id
         JOIN users u ON u.id = p.userId
         WHERE pm.mediaItemType = 'book' ORDER BY p.id, pm.\"order\"",
    ];
    for sql in lists {
        let mut query = db.prepare(sql)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let id: String = row.get("id")?;
            if library.collections.last().is_none_or(|c| c.id != id) {
                let user: Option<String> = row.get("username")?;
                if let Some(user) = &user {
                    library.users.entry(user.clone()).or_default();
                }
                let changed: Option<String> = row.get("updatedAt")?;
                library.collections.push(ImportCollection {
                    id,
                    user,
                    name: row.get("name")?,
                    description: row
                        .get::<_, Option<String>>("description")?
                        .and_then(|d| plain_text(&d)),
                    books: Vec::new(),
                    changed: changed.as_deref().and_then(time).unwrap_or_default(),
                });
            }
            let book = by_book.get(&row.get::<_, String>("book")?);
            if let Some(list) = library.collections.last_mut() {
                list.books.extend(book);
            }
        }
    }
    Ok(library)
}

/// A UUID for something without one, always the same.
fn id_for(what: &str) -> String {
    let hash = Sha256::digest(format!("audiobookshelf {what}"));
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&hash[..16]);
    uuid::Builder::from_random_bytes(bytes)
        .into_uuid()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn its_times_are_read() {
        let read = time("2026-12-01 10:00:00.250 +00:00").unwrap();
        assert_eq!(read.to_string(), "2026-12-01T10:00:00.25Z");
        assert!(time("yesterday").is_none());
    }

    #[test]
    fn other_databases_are_refused() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("a.sqlite");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE a (b)")
            .unwrap();
        assert!(
            read(&path)
                .unwrap_err()
                .to_string()
                .contains("isn't a database of Audiobookshelf")
        );
        assert!(read(Path::new("/nonexistent")).is_err());
    }
}
