// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Time spent listening and reading.

use std::collections::{BTreeMap, HashMap};

use anyhow::Result;
use jiff::{Timestamp, ToSpan, civil::Date, tz::TimeZone};
use rusqlite::{Row, params};

use super::{Answer, Db, Refusal, format, json, time};
use crate::model::{BookTime, DayTime, Details, Format, Session, SessionUpdate, Stats};

/// Sessions sent at once.
const PAGE: i64 = 100;
/// The longest one, in milliseconds.
const LONGEST: i64 = 24 * 60 * 60 * 1000;

fn stored(row: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: row.get("id")?,
        book: row.get("book")?,
        format: format(&row.get::<_, String>("format")?),
        started: time(row.get("started")?),
        ended: time(row.get("ended")?),
        seconds: row.get("seconds")?,
        device: row.get("device")?,
    })
}

#[derive(Clone, Copy, Default)]
struct Spent {
    listening: f64,
    reading: f64,
}

impl Spent {
    fn add(&mut self, format: Format, seconds: f64) {
        match format {
            Format::Audio => self.listening += seconds,
            Format::Text => self.reading += seconds,
        }
    }
}

/// Days in a row up to now, and the most there ever were. A day isn't missed until
/// it's over.
fn streaks(days: &[Date], today: Date) -> (usize, usize) {
    let (mut longest, mut run) = (0, 0);
    let mut last: Option<Date> = None;
    for &day in days {
        let follows = last.and_then(|l| l.checked_add(1.day()).ok()) == Some(day);
        run = if follows { run + 1 } else { 1 };
        longest = longest.max(run);
        last = Some(day);
    }
    let yesterday = today.checked_sub(1.day()).ok();
    let going = last.is_some_and(|l| l >= today || Some(l) == yesterday);
    (if going { run } else { 0 }, longest)
}

impl Db {
    /// Keeps a session, or what it has grown to. An older state is ignored.
    pub fn set_session(
        &mut self,
        user: &str,
        device: &str,
        id: &str,
        update: &SessionUpdate,
        now: Timestamp,
    ) -> Answer<()> {
        let invalid = |problem: &str| Ok(Err(Refusal::Invalid(problem.to_owned())));
        let started = update.started.as_millisecond();
        let ended = update.ended.min(now).as_millisecond();
        if ended < started {
            return invalid("it ends before it starts, or starts in the future");
        }
        if ended - started > LONGEST {
            return invalid("a session is at most a day long");
        }
        #[allow(clippy::cast_precision_loss)]
        let most = (ended - started) as f64 / 1000.0;
        // Some leeway, as clocks are set while playing.
        if !(0.0..=most + 60.0).contains(&update.seconds) {
            return invalid("its `seconds` are more than there were");
        }
        let has: bool = self.0.query_row(
            "SELECT EXISTS (SELECT 1 FROM editions WHERE book = ? AND format = ?)",
            [&update.book, update.format.name()],
            |r| r.get(0),
        )?;
        if !has {
            return Ok(Err(Refusal::NotFound));
        }
        self.keep_session(user, device, id, update, ended)?;
        Ok(Ok(()))
    }

    /// Without checks, for sessions from elsewhere. Whether it's news.
    pub fn keep_session(
        &self,
        user: &str,
        device: &str,
        id: &str,
        update: &SessionUpdate,
        ended: i64,
    ) -> Result<bool> {
        let kept = self.0.execute(
            "INSERT INTO sessions (user, id, book, format, started, ended, seconds, device)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT (user, id) DO UPDATE SET ended = excluded.ended,
                seconds = excluded.seconds, started = excluded.started
             WHERE excluded.ended > ended",
            params![
                user,
                id,
                update.book,
                update.format.name(),
                update.started.as_millisecond(),
                ended,
                update.seconds,
                device,
            ],
        )?;
        Ok(kept > 0)
    }

    pub fn delete_session(&self, user: &str, id: &str) -> Result<bool> {
        let deleted = self
            .0
            .execute("DELETE FROM sessions WHERE user = ? AND id = ?", [user, id])?;
        Ok(deleted > 0)
    }

    /// Someone's sessions, the latest first, a page at a time.
    pub fn sessions(
        &self,
        user: &str,
        book: Option<&str>,
        before: Option<Timestamp>,
    ) -> Result<Vec<Session>> {
        let mut query = self.0.prepare(
            "SELECT * FROM sessions WHERE user = ?1 AND (?2 IS NULL OR book = ?2)
                AND (?3 IS NULL OR started < ?3)
             ORDER BY started DESC, id LIMIT ?4",
        )?;
        let before = before.map(Timestamp::as_millisecond);
        let rows = query.query_map(params![user, book, before, PAGE], stored)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Adds up someone's time from one day to another, both included.
    pub fn stats(
        &self,
        user: &str,
        from: Option<Date>,
        to: Option<Date>,
        zone: &TimeZone,
        now: Timestamp,
    ) -> Result<Stats> {
        let day = |at: i64| time(at).to_zoned_datetime(zone.clone()).date();
        let within = |day: Date| from.is_none_or(|f| day >= f) && to.is_none_or(|t| day <= t);

        let mut days: BTreeMap<Date, Spent> = BTreeMap::new();
        let mut books: HashMap<String, Spent> = HashMap::new();
        let (mut all, mut sessions) = (Spent::default(), 0);
        let mut query = self.0.prepare(
            "SELECT book, format, started, seconds FROM sessions WHERE user = ? AND seconds > 0",
        )?;
        let mut rows = query.query([user])?;
        while let Some(row) = rows.next()? {
            let on = day(row.get(2)?);
            let (kind, seconds) = (format(&row.get::<_, String>(1)?), row.get(3)?);
            days.entry(on).or_default().add(kind, seconds);
            if within(on) {
                sessions += 1;
                all.add(kind, seconds);
                books.entry(row.get(0)?).or_default().add(kind, seconds);
            }
        }
        let dates: Vec<Date> = days.keys().copied().collect();
        let (streak, longest_streak) = streaks(&dates, now.to_zoned_datetime(zone.clone()).date());

        let mut query = self.0.prepare(
            "SELECT finished FROM progress WHERE user = ? AND finished IS NOT NULL AND NOT cleared",
        )?;
        let finished: Vec<i64> = query
            .query_map([user], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let finished = finished.into_iter().filter(|at| within(day(*at))).count();

        let mut titles = self.0.prepare("SELECT details FROM books WHERE id = ?")?;
        let mut by_book = Vec::new();
        for (book, spent) in books {
            let details: Details = titles.query_row([&book], |r| json(r, "details"))?;
            by_book.push(BookTime {
                book,
                title: details.title,
                listening: spent.listening,
                reading: spent.reading,
            });
        }
        let total = |b: &BookTime| b.listening + b.reading;
        by_book.sort_by(|a, b| {
            total(b)
                .total_cmp(&total(a))
                .then_with(|| a.title.cmp(&b.title))
        });
        Ok(Stats {
            listening: all.listening,
            reading: all.reading,
            sessions,
            finished,
            streak,
            longest_streak,
            days: days
                .into_iter()
                .filter(|(day, _)| within(*day))
                .map(|(day, spent)| DayTime {
                    date: day.to_string(),
                    listening: spent.listening,
                    reading: spent.reading,
                })
                .collect(),
            books: by_book,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    #[test]
    fn streaks_last_until_a_day_is_missed() {
        let days = [
            date(2026, 12, 20),
            date(2026, 12, 30),
            date(2026, 12, 31),
            date(2027, 1, 1),
        ];
        assert_eq!(streaks(&days, date(2027, 1, 1)), (3, 3));
        assert_eq!(streaks(&days, date(2027, 1, 2)), (3, 3));
        assert_eq!(streaks(&days, date(2027, 1, 3)), (0, 3));
        assert_eq!(streaks(&[], date(2027, 1, 3)), (0, 0));
    }
}
