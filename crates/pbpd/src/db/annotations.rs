// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Bookmarks and highlights.

use anyhow::{Context, Result};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::{
    Answer, Db, Editions, Refusal, both_places, editions, json_or_null, next_seq, text, time,
};
use crate::model::{Annotation, AnnotationKind, AnnotationResult, AnnotationUpdate, TextPlace};

/// The longest quote or note, in characters.
const LONGEST: usize = 20_000;

struct Stored {
    annotation: Annotation,
    fraction: f64,
}

fn stored(row: &Row) -> rusqlite::Result<Stored> {
    let kind: String = row.get("kind")?;
    Ok(Stored {
        fraction: row.get("fraction")?,
        annotation: Annotation {
            id: row.get("id")?,
            book: row.get("book")?,
            kind: if kind == "highlight" {
                AnnotationKind::Highlight
            } else {
                AnnotationKind::Bookmark
            },
            audio: row.get("audio")?,
            text: json_or_null(row, "text")?,
            end_audio: row.get("end_audio")?,
            end_text: json_or_null(row, "end_text")?,
            quote: row.get("quote")?,
            note: row.get("note")?,
            color: row.get("color")?,
            created: time(row.get("created")?),
            changed: time(row.get("changed")?),
            seq: row.get("seq")?,
        },
    })
}

/// With its places in the other format worked out.
fn view(stored: Stored, editions: &Editions) -> Annotation {
    let Stored {
        mut annotation,
        fraction,
    } = stored;
    if annotation.end_audio.is_some() || annotation.end_text.is_some() {
        let total = annotation
            .end_text
            .as_ref()
            .and_then(|t| t.total)
            .unwrap_or(fraction);
        (annotation.end_audio, annotation.end_text) =
            both_places(annotation.end_audio, annotation.end_text, total, editions);
    }
    (annotation.audio, annotation.text) =
        both_places(annotation.audio, annotation.text, fraction, editions);
    annotation
}

/// How far into the book a place is, from 0 to 1, in the format it's in.
#[allow(clippy::cast_precision_loss)]
fn fraction(
    editions: &Editions,
    audio: Option<f64>,
    text: Option<&TextPlace>,
) -> Result<f64, &'static str> {
    match (audio, text) {
        (Some(seconds), None) => {
            let length = editions
                .audio
                .as_ref()
                .ok_or("it isn't an audiobook")?
                .duration;
            // Lengths are rounded differently by different players.
            if !(0.0..=length + 1.0).contains(&seconds) {
                return Err("that place isn't in the audio");
            }
            Ok((seconds / length).min(1.0))
        }
        (None, Some(place)) => {
            let edition = editions.text.as_ref().ok_or("it isn't an ebook")?;
            let Some(index) = &edition.text else {
                let total = place.total.filter(|t| (0.0..=1.0).contains(t));
                return total.ok_or("this ebook's places are a `total` from 0 to 1");
            };
            let offset = index.offset(place).ok_or("that place isn't in the text")?;
            Ok(offset / index.length.max(1) as f64)
        }
        _ => Err("give a place in the audio or the text"),
    }
}

fn check(editions: &Editions, update: &AnnotationUpdate) -> Result<f64, &'static str> {
    let long = |t: &Option<String>, most| t.as_ref().is_some_and(|t| t.chars().count() > most);
    if long(&update.quote, LONGEST) || long(&update.note, LONGEST) || long(&update.color, 32) {
        return Err("its quote, note or color is too long");
    }
    let places = [&update.text, &update.end_text];
    if places.into_iter().flatten().any(TextPlace::is_too_long) {
        return Err("its place's href or locator is too long");
    }
    let start = fraction(editions, update.audio, update.text.as_ref())?;
    let has_end = update.end_audio.is_some() || update.end_text.is_some();
    match update.kind {
        AnnotationKind::Bookmark if has_end => Err("a bookmark has no end"),
        AnnotationKind::Bookmark => Ok(start),
        AnnotationKind::Highlight => {
            if update.audio.is_some() != update.end_audio.is_some() {
                return Err("a highlight ends in the format it starts in");
            }
            let end = fraction(editions, update.end_audio, update.end_text.as_ref())?;
            if end < start {
                Err("it ends before it starts")
            } else {
                Ok(start)
            }
        }
    }
}

fn find(db: &Connection, user: &str, id: &str) -> Result<Option<Annotation>> {
    let found = db
        .query_row(
            "SELECT * FROM annotations WHERE user = ? AND id = ? AND NOT deleted",
            [user, id],
            stored,
        )
        .optional()?;
    found
        .map(|s| {
            let editions = editions(db, &s.annotation.book)?;
            Ok(view(s, &editions))
        })
        .transpose()
}

/// Moves annotations to another book: all of them, or only those in the text.
pub(super) fn move_to(tx: &Transaction, from: &str, to: &str, only_text: bool) -> Result<()> {
    let mut query =
        tx.prepare("SELECT user, id FROM annotations WHERE book = ? AND (NOT ? OR audio IS NULL)")?;
    let rows = query.query_map(params![from, only_text], |r| Ok((r.get(0)?, r.get(1)?)))?;
    let moving: Vec<(String, String)> = rows.collect::<Result<_, _>>()?;
    for (user, id) in moving {
        tx.execute(
            "UPDATE annotations SET book = ?, seq = ? WHERE user = ? AND id = ?",
            params![to, next_seq(tx)?, user, id],
        )?;
    }
    Ok(())
}

impl Db {
    /// When an annotation was last changed or deleted, if there ever was one.
    pub fn annotation_changed(&self, user: &str, id: &str) -> Result<Option<Timestamp>> {
        let changed = self.0.query_row(
            "SELECT changed FROM annotations WHERE user = ? AND id = ?",
            [user, id],
            |r| r.get(0),
        );
        Ok(changed.optional()?.map(time))
    }

    /// Someone's annotations, in one book or all, in the order of the book.
    pub fn annotations(&self, user: &str, book: Option<&str>) -> Result<Vec<Annotation>> {
        let mut query = self.0.prepare(
            "SELECT a.* FROM annotations a JOIN books b ON b.id = a.book
             WHERE a.user = ?1 AND (?2 IS NULL OR a.book = ?2) AND NOT a.deleted AND b.available
             ORDER BY b.sort_title, b.id, a.fraction, a.created",
        )?;
        let rows = query.query_map(params![user, book], stored)?;
        let mut all: Vec<Annotation> = Vec::new();
        let mut of: Option<(String, Editions)> = None;
        for row in rows {
            let row = row?;
            let id = &row.annotation.book;
            if of.as_ref().is_none_or(|(book, _)| book != id) {
                of = Some((id.clone(), editions(&self.0, id)?));
            }
            let (_, editions) = of.as_ref().context("it was just read")?;
            all.push(view(row, editions));
        }
        // Marks made in the audio and in the text are only in order together once
        // they're in the same format. This keeps the books in theirs.
        for one in all.chunk_by_mut(|a, b| a.book == b.book) {
            if one.iter().all(|a| a.audio.is_some()) {
                one.sort_by(|a, b| a.audio.unwrap_or(0.0).total_cmp(&b.audio.unwrap_or(0.0)));
            }
        }
        Ok(all)
    }

    /// The ones that changed after a change and up to another, and the ids of those
    /// that were deleted.
    pub(super) fn annotations_since(
        &self,
        user: &str,
        since: i64,
        until: i64,
    ) -> Result<(Vec<Annotation>, Vec<String>)> {
        let mut query = self.0.prepare(
            "SELECT * FROM annotations WHERE user = ? AND seq > ? AND seq <= ? ORDER BY seq",
        )?;
        let rows = query.query_map(params![user, since, until], |r| {
            Ok((r.get::<_, bool>("deleted")?, stored(r)?))
        })?;
        let (mut all, mut deleted) = (Vec::new(), Vec::new());
        for row in rows {
            let (gone, row) = row?;
            if gone {
                deleted.push(row.annotation.id);
            } else {
                let editions = editions(&self.0, &row.annotation.book)?;
                all.push(view(row, &editions));
            }
        }
        Ok((all, deleted))
    }

    /// Makes or changes one, unless it was changed or deleted later elsewhere.
    pub fn set_annotation(
        &mut self,
        user: &str,
        id: &str,
        update: &AnnotationUpdate,
        now: Timestamp,
    ) -> Answer<AnnotationResult> {
        let tx = self.0.transaction()?;
        let changed = update.changed.unwrap_or(now).min(now).as_millisecond();
        let before: Option<(i64, i64, bool)> = tx
            .query_row(
                "SELECT created, changed, deleted FROM annotations WHERE user = ? AND id = ?",
                [user, id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((_, last, deleted)) = before
            && (last > changed || (deleted && last == changed))
        {
            if deleted {
                return Ok(Err(Refusal::Gone));
            }
            let annotation = find(&tx, user, id)?.context("it was just there")?;
            return Ok(Ok(AnnotationResult {
                accepted: false,
                annotation,
            }));
        }
        let editions = editions(&tx, &update.book)?;
        if editions.audio.is_none() && editions.text.is_none() {
            return Ok(Err(Refusal::NotFound));
        }
        let fraction = match check(&editions, update) {
            Ok(fraction) => fraction,
            Err(problem) => return Ok(Err(Refusal::Invalid(problem.to_owned()))),
        };
        let length = editions.audio.as_ref().map_or(0.0, |a| a.duration);
        let created = update.created.map(|c| c.min(now).as_millisecond());
        let kind = match update.kind {
            AnnotationKind::Bookmark => "bookmark",
            AnnotationKind::Highlight => "highlight",
        };
        tx.execute(
            "INSERT OR REPLACE INTO annotations
                (user, id, book, kind, audio, text, fraction, end_audio, end_text, quote, note,
                 color, created, changed, seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                user,
                id,
                update.book,
                kind,
                update.audio.map(|at| at.min(length)),
                update.text.as_ref().map(text).transpose()?,
                fraction,
                update.end_audio.map(|at| at.min(length)),
                update.end_text.as_ref().map(text).transpose()?,
                update.quote,
                update.note,
                update.color,
                created.or(before.map(|b| b.0)).unwrap_or(changed),
                changed,
                next_seq(&tx)?,
            ],
        )?;
        let annotation = find(&tx, user, id)?.context("it was just stored")?;
        tx.commit()?;
        Ok(Ok(AnnotationResult {
            accepted: true,
            annotation,
        }))
    }

    /// Deletes one, unless it was changed later than `at`.
    pub fn delete_annotation(&mut self, user: &str, id: &str, at: Timestamp) -> Result<()> {
        let tx = self.0.transaction()?;
        let seq = next_seq(&tx)?;
        let deleted = tx.execute(
            "UPDATE annotations SET deleted = 1, text = NULL, end_text = NULL, quote = NULL,
                note = NULL, changed = ?1, seq = ?2
             WHERE user = ?3 AND id = ?4 AND NOT deleted AND changed <= ?1",
            params![at.as_millisecond(), seq, user, id],
        )?;
        if deleted > 0 {
            tx.commit()?;
        }
        Ok(())
    }
}
