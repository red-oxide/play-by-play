// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Collections: lists of books someone made, for themselves or for everyone.

use std::collections::HashSet;

use anyhow::{Context, Result};
use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use super::{Answer, Db, Refusal, SUMMARY, json, next_seq, summary, text, time};
use crate::model::{BookSummary, Collection, CollectionResult, CollectionUpdate};

/// The most books in one.
const MOST_BOOKS: usize = 5000;

fn stored(row: &Row) -> rusqlite::Result<Collection> {
    Ok(Collection {
        id: row.get("id")?,
        name: row.get("name")?,
        description: row.get("description")?,
        owner: row.get("owner")?,
        shared: row.get("shared")?,
        books: json(row, "books")?,
        created: time(row.get("created")?),
        changed: time(row.get("changed")?),
        seq: row.get("seq")?,
    })
}

fn find(db: &Connection, id: &str) -> Result<Option<(Collection, bool)>> {
    let found = db.query_row("SELECT * FROM collections WHERE id = ?", [id], |r| {
        Ok((stored(r)?, r.get("deleted")?))
    });
    Ok(found.optional()?)
}

/// Whether someone may see a collection, and whether they may change it.
fn rights(collection: &Collection, user: &str, admin: bool) -> (bool, bool) {
    let own = collection.owner == user;
    (
        own || collection.shared,
        own || (collection.shared && admin),
    )
}

/// Puts one book in the place of another, as they're the same one now.
pub(super) fn replace(tx: &Transaction, old: &str, new: &str) -> Result<()> {
    let mut query = tx.prepare("SELECT id, books FROM collections WHERE NOT deleted")?;
    let rows = query.query_map([], |r| Ok((r.get(0)?, json(r, "books")?)))?;
    let all: Vec<(String, Vec<String>)> = rows.collect::<Result<_, _>>()?;
    for (id, mut books) in all {
        if !books.iter().any(|b| b == old) {
            continue;
        }
        for book in &mut books {
            if book == old {
                new.clone_into(book);
            }
        }
        let mut seen = HashSet::new();
        books.retain(|b| seen.insert(b.clone()));
        tx.execute(
            "UPDATE collections SET books = ?, seq = ? WHERE id = ?",
            params![text(&books)?, next_seq(tx)?, id],
        )?;
    }
    Ok(())
}

impl Db {
    /// When a collection was last changed or deleted, if there ever was one.
    pub fn collection_changed(&self, id: &str) -> Result<Option<Timestamp>> {
        Ok(find(&self.0, id)?.map(|(c, _)| c.changed))
    }

    /// Someone's own collections, and everyone's shared ones, by name.
    pub fn collections(&self, user: &str) -> Result<Vec<Collection>> {
        let mut query = self.0.prepare(
            "SELECT * FROM collections WHERE NOT deleted AND (owner = ? OR shared)
             ORDER BY name COLLATE NOCASE, id",
        )?;
        let rows = query.query_map([user], stored)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// A collection with its books, in its order. Books whose files are missing are
    /// only in its list.
    pub fn collection(
        &self,
        user: &str,
        id: &str,
    ) -> Result<Option<(Collection, Vec<BookSummary>)>> {
        let found = find(&self.0, id)?.filter(|(c, deleted)| !deleted && rights(c, user, false).0);
        let Some((collection, _)) = found else {
            return Ok(None);
        };
        let mut query = self
            .0
            .prepare(&format!("{SUMMARY} WHERE b.available AND b.id = ?"))?;
        let mut books = Vec::new();
        for id in &collection.books {
            books.extend(query.query_row([id], summary).optional()?);
        }
        Ok(Some((collection, books)))
    }

    /// The ones that changed after a change and up to another, and the ids of those
    /// that are gone, or that someone can't see any more.
    pub(super) fn collections_since(
        &self,
        user: &str,
        since: i64,
        until: i64,
    ) -> Result<(Vec<Collection>, Vec<String>)> {
        let mut query = self
            .0
            .prepare("SELECT * FROM collections WHERE seq > ? AND seq <= ? ORDER BY seq")?;
        let rows = query.query_map([since, until], |r| {
            Ok((stored(r)?, r.get::<_, bool>("deleted")?))
        })?;
        let (mut all, mut gone) = (Vec::new(), Vec::new());
        for row in rows {
            let (collection, deleted) = row?;
            if !deleted && rights(&collection, user, false).0 {
                all.push(collection);
            } else {
                gone.push(collection.id);
            }
        }
        Ok((all, gone))
    }

    /// Makes or replaces one, unless it was changed or deleted later elsewhere.
    pub fn set_collection(
        &mut self,
        user: &str,
        admin: bool,
        id: &str,
        update: &CollectionUpdate,
        now: Timestamp,
    ) -> Answer<CollectionResult> {
        let tx = self.0.transaction()?;
        let changed = update.changed.unwrap_or(now).min(now).as_millisecond();
        let before = find(&tx, id)?;
        if let Some((collection, deleted)) = &before {
            let (see, change) = rights(collection, user, admin);
            if !see {
                return Ok(Err(Refusal::NotFound));
            }
            if !change {
                return Ok(Err(Refusal::Forbidden));
            }
            let last = collection.changed.as_millisecond();
            if *deleted && last >= changed {
                return Ok(Err(Refusal::Gone));
            }
            if last > changed {
                let collection = collection.clone();
                return Ok(Ok(CollectionResult {
                    accepted: false,
                    collection,
                }));
            }
        }
        let invalid = |problem: &str| Ok(Err(Refusal::Invalid(problem.to_owned())));
        let name = update.name.trim();
        if name.is_empty() || name.chars().count() > 200 {
            return invalid("a collection needs a name of 1 to 200 characters");
        }
        if update
            .description
            .as_ref()
            .is_some_and(|d| d.chars().count() > 20_000)
        {
            return invalid("its description is too long");
        }
        if update.books.len() > MOST_BOOKS {
            return invalid("that's too many books for a collection");
        }
        let mut seen = HashSet::new();
        let mut books = update.books.clone();
        books.retain(|b| seen.insert(b.clone()));
        for book in &books {
            let known: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM books WHERE id = ?)",
                [book],
                |r| r.get(0),
            )?;
            if !known {
                return invalid(&format!("there's no book {book}"));
            }
        }
        let (owner, created) = before.map_or_else(
            || (user.to_owned(), changed),
            |(c, _)| (c.owner, c.created.as_millisecond()),
        );
        tx.execute(
            "INSERT OR REPLACE INTO collections
                (id, owner, name, description, shared, books, created, changed, seq)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                owner,
                name,
                update.description,
                update.shared,
                text(&books)?,
                created,
                changed,
                next_seq(&tx)?,
            ],
        )?;
        let (collection, _) = find(&tx, id)?.context("it was just stored")?;
        tx.commit()?;
        Ok(Ok(CollectionResult {
            accepted: true,
            collection,
        }))
    }

    /// Deletes one, unless it was changed later than `at`. The books stay.
    pub fn delete_collection(
        &mut self,
        user: &str,
        admin: bool,
        id: &str,
        at: Timestamp,
    ) -> Answer<()> {
        let tx = self.0.transaction()?;
        let Some((collection, false)) = find(&tx, id)? else {
            return Ok(Ok(()));
        };
        match rights(&collection, user, admin) {
            (false, _) => return Ok(Err(Refusal::NotFound)),
            (true, false) => return Ok(Err(Refusal::Forbidden)),
            (true, true) => {}
        }
        let seq = next_seq(&tx)?;
        let deleted = tx.execute(
            "UPDATE collections SET deleted = 1, name = '', description = NULL, books = '[]',
                changed = ?1, seq = ?2 WHERE id = ?3 AND changed <= ?1",
            params![at.as_millisecond(), seq, id],
        )?;
        if deleted > 0 {
            tx.commit()?;
        }
        Ok(Ok(()))
    }
}
