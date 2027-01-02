// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Takes over from Audiobookshelf: `pbp` reads its database and
//! sends this, and the server finds the same books here.

use std::{
    collections::{BTreeMap, HashMap},
    ops::DerefMut,
};

use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    db::{Db, OnDisk},
    model::{
        AnnotationUpdate, Chapter, CollectionUpdate, Details, Format, ProgressUpdate,
        SessionUpdate, TextPlace,
    },
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Import {
    pub books: Vec<ImportBook>,
    pub collections: Vec<ImportCollection>,
    /// Whose shared collections become, as they belong to nobody there.
    pub shared_owner: String,
    /// Only say what would happen.
    pub dry_run: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImportBook {
    /// The folder or file it's in.
    pub path: String,
    pub details: Details,
    pub chapters: Vec<Chapter>,
    pub progress: Vec<ImportProgress>,
    pub bookmarks: Vec<ImportBookmark>,
    pub sessions: Vec<ImportSession>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportBookmark {
    /// Always the same for the same one, so it isn't taken twice.
    pub id: String,
    pub user: String,
    pub audio: f64,
    pub note: String,
    pub created: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportSession {
    pub id: String,
    pub user: String,
    pub started: Timestamp,
    pub ended: Timestamp,
    pub seconds: f64,
}

/// A collection, or somebody's playlist.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportCollection {
    pub id: String,
    /// None for a shared one.
    pub user: Option<String>,
    pub name: String,
    pub description: Option<String>,
    /// Which of the imported books are in it, in order.
    pub books: Vec<usize>,
    pub changed: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ImportProgress {
    pub user: String,
    pub audio: Option<f64>,
    /// How far into the text, from 0 to 1.
    pub text: Option<f64>,
    pub started: Timestamp,
    pub finished: Option<Timestamp>,
    pub at: Timestamp,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ImportReport {
    /// What came of each book, in the order they were sent.
    pub books: Vec<Imported>,
    pub collections: usize,
    pub problems: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Imported {
    /// The book here; None when there's none like it.
    pub book: Option<String>,
    /// How many details were taken.
    pub details: usize,
    pub chapters: bool,
    /// Whose place was taken. Not those who have been in it here since.
    pub progress: Vec<String>,
    pub bookmarks: usize,
    pub sessions: usize,
    pub problems: Vec<String>,
}

const DEVICE: &str = "Audiobookshelf";

/// `db` is locked for a book at a time, so the server keeps answering meanwhile.
pub fn run<D>(db: impl Fn() -> D, import: &Import, now: Timestamp) -> Result<ImportReport>
where
    D: DerefMut<Target = Db>,
{
    // The formats each book here is in, and the details its files give.
    let mut here: BTreeMap<String, Vec<OnDisk>> = BTreeMap::new();
    for edition in db().on_disk()? {
        here.entry(edition.book.clone()).or_default().push(edition);
    }
    let mut by_path: HashMap<String, &String> = HashMap::new();
    let mut by_key: HashMap<String, Vec<&String>> = HashMap::new();
    for (id, editions) in &here {
        for edition in editions {
            // A folder there can be a file here, as ebooks are found by name.
            for path in edition
                .files
                .iter()
                .flat_map(|f| [Some(f.as_path()), f.parent()])
            {
                let path = path.unwrap_or(&edition.path).display().to_string();
                by_path.entry(path).or_insert(id);
            }
        }
        for edition in editions {
            by_path.insert(edition.path.display().to_string(), id);
        }
        for key in editions[0].details.keys() {
            by_key.entry(key).or_default().push(id);
        }
    }
    let mut results = Vec::new();
    for book in &import.books {
        let like = || {
            let keys = book.details.keys();
            let mut ids = keys.iter().filter_map(|k| by_key.get(k)).flatten();
            ids.find(|id| here[**id][0].details.same_book(&book.details))
                .copied()
        };
        let found = by_path
            .get(book.path.trim_end_matches('/'))
            .copied()
            .or_else(like);
        let mut done = Imported {
            book: found.cloned(),
            ..Imported::default()
        };
        if let Some(id) = found {
            let formats: Vec<Format> = here[id].iter().map(|e| e.format).collect();
            one(
                &mut db(),
                id,
                &formats,
                book,
                import.dry_run,
                now,
                &mut done,
            )?;
        }
        results.push(done);
    }
    let mut report = ImportReport {
        books: results,
        ..ImportReport::default()
    };
    lists(&mut db(), import, now, &mut report)?;
    Ok(report)
}

/// Takes the collections, with the books in them that are here.
fn lists(db: &mut Db, import: &Import, now: Timestamp, report: &mut ImportReport) -> Result<()> {
    for list in &import.collections {
        let books = list
            .books
            .iter()
            .filter_map(|i| report.books.get(*i)?.book.clone());
        let books: Vec<String> = books.collect();
        if books.is_empty() {
            continue;
        }
        let update = CollectionUpdate {
            name: list.name.clone(),
            description: list.description.clone(),
            shared: list.user.is_none(),
            books,
            changed: Some(list.changed),
        };
        let owner = list.user.as_ref().unwrap_or(&import.shared_owner);
        // Anything that was done to it here since stays.
        if db
            .collection_changed(&list.id)?
            .is_some_and(|at| at >= list.changed)
        {
            continue;
        }
        if !import.dry_run
            && let Err(problem) = db.set_collection(owner, true, &list.id, &update, now)?
        {
            report
                .problems
                .push(format!("collection {}: {problem}", list.name));
            continue;
        }
        report.collections += 1;
    }
    Ok(())
}

fn one(
    db: &mut Db,
    id: &str,
    formats: &[Format],
    book: &ImportBook,
    dry_run: bool,
    now: Timestamp,
    done: &mut Imported,
) -> Result<()> {
    if !dry_run {
        done.details = db.suggest(id, &book.details)?;
    }
    let ours = db.book(id, "")?.and_then(|b| b.audio).map(|a| a.chapters);
    let differ = ours.is_some_and(|ours| {
        ours.len() != book.chapters.len()
            || ours
                .iter()
                .zip(&book.chapters)
                .any(|(a, b)| a.title != b.title || (a.start - b.start).abs() > 1.0)
    });
    if differ && !book.chapters.is_empty() && !db.has_own_chapters(id)? {
        if dry_run {
            done.chapters = true;
        } else {
            match db.set_chapters(id, Some(&book.chapters))? {
                Ok(()) => done.chapters = true,
                Err(problem) => done.problems.push(format!("chapters: {problem}")),
            }
        }
    }
    for progress in &book.progress {
        if db
            .last_at(id, &progress.user)?
            .is_some_and(|at| at >= progress.at)
        {
            continue;
        }
        let audio = progress.audio.filter(|_| formats.contains(&Format::Audio));
        let text = progress
            .text
            .filter(|_| formats.contains(&Format::Text) && audio.is_none());
        if audio.is_none() && text.is_none() {
            done.problems.push(format!(
                "{}'s place is in a format that isn't here",
                progress.user
            ));
            continue;
        }
        if !dry_run {
            let update = ProgressUpdate {
                at: Some(progress.at),
                audio,
                text: text.map(|total| TextPlace {
                    total: Some(total),
                    ..TextPlace::default()
                }),
                finished: Some(progress.finished.is_some()),
            };
            match db.set_progress(id, &progress.user, DEVICE, &update, now)? {
                Ok(_) => db.backdate(id, &progress.user, progress.started, progress.finished)?,
                Err(problem) => {
                    done.problems
                        .push(format!("{}'s place: {problem}", progress.user));
                    continue;
                }
            }
        }
        done.progress.push(progress.user.clone());
    }
    if !formats.contains(&Format::Audio) {
        return Ok(());
    }
    for bookmark in &book.bookmarks {
        let changed = db.annotation_changed(&bookmark.user, &bookmark.id)?;
        if changed.is_some_and(|at| at >= bookmark.created) {
            continue;
        }
        let update = AnnotationUpdate {
            book: id.to_owned(),
            audio: Some(bookmark.audio),
            note: Some(bookmark.note.clone()).filter(|n| !n.trim().is_empty()),
            created: Some(bookmark.created),
            changed: Some(bookmark.created),
            ..AnnotationUpdate::default()
        };
        if !dry_run
            && let Err(problem) = db.set_annotation(&bookmark.user, &bookmark.id, &update, now)?
        {
            done.problems.push(format!("a bookmark: {problem}"));
            continue;
        }
        done.bookmarks += 1;
    }
    for session in &book.sessions {
        let update = SessionUpdate {
            book: id.to_owned(),
            format: Format::Audio,
            started: session.started,
            ended: session.ended,
            seconds: session.seconds,
        };
        let ended = session.ended.as_millisecond();
        if dry_run || db.keep_session(&session.user, DEVICE, &session.id, &update, ended)? {
            done.sessions += 1;
        }
    }
    Ok(())
}
