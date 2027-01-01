// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Takes over from Audiobookshelf: `pbp` reads its database and
//! sends this, and the server finds the same books here.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{
    db::{Db, OnDisk},
    model::{Chapter, Details, Format, ProgressUpdate, TextPlace},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Import {
    pub books: Vec<ImportBook>,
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

/// What came of each book, in the order they were sent.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Imported {
    /// The book here; None when there's none like it.
    pub book: Option<String>,
    /// How many details were taken.
    pub details: usize,
    pub chapters: bool,
    /// Whose place was taken. Not those who have been in it here since.
    pub progress: Vec<String>,
    pub problems: Vec<String>,
}

const DEVICE: &str = "Audiobookshelf";

pub fn run(db: &mut Db, import: &Import, now: Timestamp) -> Result<Vec<Imported>> {
    // The formats each book here is in, and the details its files give.
    let mut here: BTreeMap<String, Vec<OnDisk>> = BTreeMap::new();
    for edition in db.on_disk()? {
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
            one(db, id, &formats, book, import.dry_run, now, &mut done)?;
        }
        results.push(done);
    }
    Ok(results)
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
    Ok(())
}
