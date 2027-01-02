// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Groups books by series, people and genre, and filters and sorts them.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
};

use jiff::Timestamp;
use serde::Deserialize;
use utoipa::{IntoParams, ToSchema};

use crate::{
    details::{letters, natural},
    model::{BookSummary, Genre, Person, ReadingStatus, SeriesBook, SeriesGroup},
};

/// How far a reader is in the books they started, and when they were last there.
pub type Statuses = HashMap<String, (ReadingStatus, Timestamp)>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Sort {
    /// From A to Z, without "The" and the like.
    #[default]
    Title,
    /// The newest in the library first.
    Added,
    /// The ones you were in last first, then the ones you never started.
    Read,
}

/// Which books to list. They have to fit all of these.
#[derive(Clone, Debug, Default, Deserialize, IntoParams)]
#[serde(default)]
#[into_params(parameter_in = Query)]
pub struct Filter {
    /// Words that all have to be in the title, subtitle, series, or a name.
    pub q: Option<String>,
    /// An author's name, in any of the ways `/authors` takes for the same.
    pub author: Option<String>,
    pub narrator: Option<String>,
    /// A series' name. `/series` has its books in reading order.
    pub series: Option<String>,
    pub genre: Option<String>,
    /// How far you are in it.
    pub status: Option<ReadingStatus>,
    /// By title when left out.
    pub sort: Option<Sort>,
}

/// "Tolkien, J.R.R." is "J.R.R. Tolkien", but "Kurt Vonnegut, Jr." stays.
fn first_name_first(name: &str) -> String {
    match name.split_once(',') {
        Some((last, first))
            if !first.trim().is_empty()
                && !matches!(letters(first).as_str(), "jr" | "sr" | "ii" | "iii" | "iv") =>
        {
            format!("{} {}", first.trim(), last.trim())
        }
        _ => name.trim().to_owned(),
    }
}

/// The same for every spelling of a name that only differs in case, spaces,
/// punctuation and which part comes first. Initials aren't matched with names, as
/// J. Smith can be John or Jane.
fn person_key(name: &str) -> String {
    or_itself(letters(&first_name_first(name)).replace(' ', ""), name)
}

fn series_key(name: &str) -> String {
    let plain = letters(name);
    let rest = ["the ", "a ", "an "]
        .iter()
        .find_map(|a| plain.strip_prefix(a));
    or_itself(rest.unwrap_or(&plain).to_owned(), name)
}

fn genre_key(name: &str) -> String {
    or_itself(letters(name), name)
}

/// For names with nothing but symbols in them.
fn or_itself(key: String, name: &str) -> String {
    if key.is_empty() {
        name.trim().to_lowercase()
    } else {
        key
    }
}

/// "Tolkien, J. R. R."
fn sort_name(name: &str) -> String {
    let name = first_name_first(name);
    // "Jr." isn't what anyone looks under.
    let (main, suffix) = name.split_once(',').unwrap_or((&name, ""));
    match main.trim().rsplit_once(' ') {
        Some((first, last)) if suffix.is_empty() => format!("{last}, {first}"),
        Some((first, last)) => format!("{last}, {first}, {}", suffix.trim()),
        None => name,
    }
}

/// Books under one key, and how often each spelling of its name is used.
#[derive(Default)]
struct Group<T> {
    spellings: BTreeMap<String, usize>,
    books: Vec<T>,
}

impl<T> Group<T> {
    /// The spelling used the most; of those, the longest, which says the most.
    fn name(&self) -> String {
        let best = self
            .spellings
            .iter()
            .max_by_key(|(name, count)| (**count, name.chars().count()));
        best.map(|(name, _)| name.clone()).unwrap_or_default()
    }
}

/// Groups books by the names each has, once under each.
fn group<T>(
    books: &[BookSummary],
    key: impl Fn(&str) -> String,
    names: impl Fn(&BookSummary) -> Vec<(String, T)>,
) -> BTreeMap<String, Group<T>> {
    let mut groups = BTreeMap::new();
    for book in books {
        let mut seen: Vec<String> = Vec::new();
        for (name, item) in names(book) {
            let key = key(&name);
            if key.is_empty() || seen.contains(&key) {
                continue;
            }
            let group: &mut Group<T> = groups.entry(key.clone()).or_insert_with(|| Group {
                spellings: BTreeMap::new(),
                books: Vec::new(),
            });
            *group.spellings.entry(name.trim().to_owned()).or_default() += 1;
            group.books.push(item);
            seen.push(key);
        }
    }
    groups
}

/// People and their books, by last name. `books` are kept in their order.
pub fn people(books: &[BookSummary], of: impl Fn(&BookSummary) -> &[String]) -> Vec<Person> {
    let groups = group(books, person_key, |book| {
        of(book)
            .iter()
            .map(|name| (name.clone(), book.clone()))
            .collect()
    });
    let mut people: Vec<Person> = groups
        .into_values()
        .map(|group| {
            let name = group.name();
            Person {
                sort_name: sort_name(&name),
                name,
                books: group.books,
            }
        })
        .collect();
    people.sort_by_cached_key(|p| p.sort_name.to_lowercase());
    people
}

pub fn genres(books: &[BookSummary]) -> Vec<Genre> {
    let groups = group(books, genre_key, |book| {
        book.genres.iter().map(|name| (name.clone(), ())).collect()
    });
    let genres = groups.into_values();
    genres
        .map(|group| Genre {
            name: group.name(),
            books: group.books.len(),
        })
        .collect()
}

/// Reading order: by number, with "1-3" before "2", and those without one last, by
/// year.
fn in_order(a: &SeriesBook, b: &SeriesBook) -> Ordering {
    let number = |book: &SeriesBook| {
        let text = book.number.as_deref().unwrap_or_default().trim();
        let end = text
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(text.len());
        text[..end].parse::<f64>().unwrap_or(f64::INFINITY)
    };
    let text = |book: &SeriesBook| book.number.clone().unwrap_or_default();
    let year = |book: &SeriesBook| book.book.year.unwrap_or(i32::MAX);
    number(a)
        .total_cmp(&number(b))
        .then_with(|| natural(&text(a), &text(b)))
        .then_with(|| year(a).cmp(&year(b)))
}

/// What to read next: what's being read, else the first unread one after those
/// that are finished, else one that was passed over.
fn next(books: &[SeriesBook]) -> Option<String> {
    let unread = |b: &&SeriesBook| b.status == ReadingStatus::Unread;
    let last = books
        .iter()
        .rposition(|b| b.status == ReadingStatus::Finished);
    let after = last.map_or(0, |last| last + 1);
    books
        .iter()
        .find(|b| b.status == ReadingStatus::Reading)
        .or_else(|| books[after..].iter().find(unread))
        .or_else(|| books.iter().find(unread))
        .map(|b| b.book.id.clone())
}

fn status(statuses: &Statuses, book: &BookSummary) -> ReadingStatus {
    statuses
        .get(&book.id)
        .map_or(ReadingStatus::Unread, |(status, _)| *status)
}

/// Series by name, with their books in reading order.
pub fn series(books: &[BookSummary], statuses: &Statuses) -> Vec<SeriesGroup> {
    let groups = group(books, series_key, |book| {
        let all = book.series.iter().map(|series| {
            let one = SeriesBook {
                number: series.number.clone(),
                status: status(statuses, book),
                book: book.clone(),
            };
            (series.name.clone(), one)
        });
        all.collect()
    });
    let groups = groups.into_values().map(|mut group| {
        group.books.sort_by(in_order);
        let summaries: Vec<BookSummary> = group.books.iter().map(|b| b.book.clone()).collect();
        let authors = people(&summaries, |b| &b.authors);
        let finished = group
            .books
            .iter()
            .filter(|b| b.status == ReadingStatus::Finished);
        SeriesGroup {
            name: group.name(),
            authors: authors.into_iter().map(|p| p.name).collect(),
            finished: finished.count(),
            next: next(&group.books),
            books: group.books,
        }
    });
    groups.collect()
}

/// The books that fit, sorted. They have to come sorted by title.
pub fn filter(
    mut books: Vec<BookSummary>,
    filter: &Filter,
    statuses: &Statuses,
) -> Vec<BookSummary> {
    if let Some(q) = &filter.q {
        let words: Vec<String> = q
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        books.retain(|b| {
            let series = b.series.iter().map(|s| &s.name);
            let all = [&b.title].into_iter().chain(&b.subtitle).chain(&b.authors);
            let all: Vec<String> = all
                .chain(&b.narrators)
                .chain(series)
                .map(|t| t.to_lowercase())
                .collect();
            words.iter().all(|w| all.iter().any(|t| t.contains(w)))
        });
    }
    if let Some(author) = filter.author.as_deref().map(person_key) {
        books.retain(|b| b.authors.iter().any(|a| person_key(a) == author));
    }
    if let Some(narrator) = filter.narrator.as_deref().map(person_key) {
        books.retain(|b| b.narrators.iter().any(|n| person_key(n) == narrator));
    }
    if let Some(series) = filter.series.as_deref().map(series_key) {
        books.retain(|b| b.series.iter().any(|s| series_key(&s.name) == series));
    }
    if let Some(genre) = filter.genre.as_deref().map(genre_key) {
        books.retain(|b| b.genres.iter().any(|g| genre_key(g) == genre));
    }
    if let Some(wanted) = filter.status {
        books.retain(|b| status(statuses, b) == wanted);
    }
    // These keep books that are equal in order of title.
    match filter.sort.unwrap_or_default() {
        Sort::Title => {}
        Sort::Added => books.sort_by_key(|b| std::cmp::Reverse(b.added)),
        Sort::Read => {
            books.sort_by_key(|b| std::cmp::Reverse(statuses.get(&b.id).map(|(_, at)| *at)));
        }
    }
    books
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Series;

    fn book(id: &str, authors: &[&str], series: &[(&str, &str)]) -> BookSummary {
        let series = series.iter().map(|(name, number)| Series {
            name: (*name).to_owned(),
            number: Some((*number).to_owned()).filter(|n| !n.is_empty()),
        });
        BookSummary {
            id: id.to_owned(),
            title: id.to_owned(),
            subtitle: None,
            authors: authors.iter().map(|a| (*a).to_owned()).collect(),
            narrators: Vec::new(),
            series: series.collect(),
            genres: Vec::new(),
            year: None,
            duration: None,
            text_type: None,
            cover: None,
            added: Timestamp::UNIX_EPOCH,
            seq: 0,
        }
    }

    fn ids(books: &[BookSummary]) -> Vec<&str> {
        books.iter().map(|b| b.id.as_str()).collect()
    }

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    #[test]
    fn spellings_of_a_name_are_one_person() {
        let books = [
            book("a", &["J.R.R. Tolkien"], &[]),
            book("b", &["J. R. R. Tolkien", "Tolkien, J.R.R."], &[]),
            book("c", &["J. R. R. Tolkien", "Jane Smith"], &[]),
            book("d", &["John Smith", "J. Smith"], &[]),
            book("e", &["Kurt Vonnegut, Jr."], &[]),
        ];
        let found = people(&books, |b| &b.authors);
        let names: Vec<_> = found
            .iter()
            .map(|p| (p.name.as_str(), p.sort_name.as_str(), p.books.len()))
            .collect();
        assert_eq!(
            names,
            [
                ("J. Smith", "Smith, J.", 1),
                ("Jane Smith", "Smith, Jane", 1),
                ("John Smith", "Smith, John", 1),
                ("J. R. R. Tolkien", "Tolkien, J. R. R.", 3),
                ("Kurt Vonnegut, Jr.", "Vonnegut, Kurt, Jr.", 1),
            ]
        );
    }

    #[test]
    fn series_are_in_reading_order() {
        let of = |id: &str, number: &str| book(id, &["Terry Pratchett"], &[("Discworld", number)]);
        let mut late = of("late", "");
        late.year = Some(2001);
        let mut early = of("early", "");
        early.year = Some(1990);
        let odd = book(
            "odd",
            &["Someone Else"],
            &[("The Discworld", "1.5"), ("Other", "1")],
        );
        let books = [
            late,
            early,
            of("ten", "10"),
            of("two", "2"),
            of("all", "1-3"),
            of("one", "1"),
            odd,
        ];
        let found = series(&books, &Statuses::new());
        assert_eq!(found.len(), 2);
        let discworld = &found[0];
        assert_eq!(discworld.name, "Discworld");
        assert_eq!(discworld.authors, ["Someone Else", "Terry Pratchett"]);
        let order: Vec<_> = discworld.books.iter().map(|b| b.book.id.as_str()).collect();
        assert_eq!(order, ["one", "all", "odd", "two", "ten", "early", "late"]);
    }

    #[test]
    fn the_next_book_follows_what_was_read() {
        let books: Vec<_> = ["1", "2", "3", "4"]
            .map(|n| book(n, &[], &[("S", n)]))
            .into();
        let next = |read: &[(&str, ReadingStatus)]| {
            let statuses = read
                .iter()
                .map(|(id, s)| ((*id).to_owned(), (*s, at(0))))
                .collect();
            let found = series(&books, &statuses).remove(0);
            (found.finished, found.next)
        };
        use ReadingStatus::{Finished, Reading};
        assert_eq!(next(&[]), (0, Some("1".into())));
        assert_eq!(next(&[("1", Finished)]), (1, Some("2".into())));
        // Starting partway in isn't passing over the ones before.
        assert_eq!(next(&[("3", Finished)]), (1, Some("4".into())));
        assert_eq!(
            next(&[("1", Finished), ("4", Finished)]),
            (2, Some("2".into()))
        );
        assert_eq!(
            next(&[("3", Finished), ("2", Reading)]),
            (1, Some("2".into()))
        );
        assert_eq!(
            next(&[
                ("1", Finished),
                ("2", Finished),
                ("3", Finished),
                ("4", Finished)
            ]),
            (4, None)
        );
    }

    #[test]
    fn genres_are_counted() {
        let mut books = [
            book("a", &[], &[]),
            book("b", &[], &[]),
            book("c", &[], &[]),
        ];
        books[0].genres = vec!["Science Fiction".into(), "science-fiction".into()];
        books[1].genres = vec!["Science Fiction".into(), "Humor".into()];
        let found: Vec<_> = genres(&books)
            .into_iter()
            .map(|g| (g.name, g.books))
            .collect();
        assert_eq!(found, [("Humor".into(), 1), ("Science Fiction".into(), 2)]);
    }

    #[test]
    fn filters_go_together() {
        let mut books = vec![
            book("a", &["Terry Pratchett"], &[("Discworld", "1")]),
            book("b", &["Terry Pratchett", "Neil Gaiman"], &[]),
            book("c", &["Neil Gaiman"], &[]),
        ];
        books[0].added = at(1);
        books[1].added = at(3);
        books[2].added = at(2);
        books[2].narrators = vec!["Neil Gaiman".into()];
        books[2].genres = vec!["Fantasy".into()];
        let statuses: Statuses = [
            ("a".to_owned(), (ReadingStatus::Finished, at(5))),
            ("c".to_owned(), (ReadingStatus::Reading, at(9))),
        ]
        .into();
        let list = |f: Filter| ids(&filter(books.clone(), &f, &statuses)).join(" ");
        let some = |text: &str| Some(text.to_owned());
        let none = Filter::default;
        assert_eq!(list(none()), "a b c");
        assert_eq!(
            list(Filter {
                author: some("pratchett, terry"),
                ..none()
            }),
            "a b"
        );
        assert_eq!(
            list(Filter {
                author: some("Neil Gaiman"),
                q: some("pratch"),
                ..none()
            }),
            "b"
        );
        assert_eq!(
            list(Filter {
                narrator: some("neil gaiman"),
                ..none()
            }),
            "c"
        );
        assert_eq!(
            list(Filter {
                series: some("the discworld"),
                ..none()
            }),
            "a"
        );
        assert_eq!(
            list(Filter {
                genre: some("fantasy"),
                ..none()
            }),
            "c"
        );
        assert_eq!(
            list(Filter {
                status: Some(ReadingStatus::Unread),
                ..none()
            }),
            "b"
        );
        assert_eq!(
            list(Filter {
                sort: Some(Sort::Added),
                ..none()
            }),
            "b c a"
        );
        assert_eq!(
            list(Filter {
                sort: Some(Sort::Read),
                ..none()
            }),
            "c a b"
        );
        assert_eq!(
            list(Filter {
                author: some("Terry"),
                ..none()
            }),
            ""
        );
    }
}
