// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Book details: what folder names and `metadata.json` say, putting sources
//! together, and telling whether two are the same book.

use std::{cmp::Ordering, collections::HashSet, path::Path};

use anyhow::{Result, bail};
use serde_json::{Map, Value};

use crate::{
    html::{self, Piece, unescape},
    model::{Details, Series},
};

pub type Edits = Map<String, Value>;

/// The most of a description that's read, in bytes.
const LONGEST_DESCRIPTION: usize = 64 * 1024;
/// The longest any other detail can be, in characters, and the most of each.
const LONGEST: usize = 1000;
const MOST: usize = 200;

fn shorten(text: &mut String, most: usize) {
    if let Some((end, _)) = text.char_indices().nth(most) {
        text.truncate(end);
    }
}

impl Details {
    /// Fills in what's missing from another source.
    pub fn or(mut self, other: Details) -> Details {
        fn list<T>(ours: &mut Vec<T>, theirs: Vec<T>) {
            if ours.is_empty() {
                *ours = theirs;
            }
        }
        if self.title.is_empty() {
            self.title = other.title;
        }
        list(&mut self.authors, other.authors);
        list(&mut self.narrators, other.narrators);
        list(&mut self.series, other.series);
        list(&mut self.genres, other.genres);
        self.subtitle = self.subtitle.or(other.subtitle);
        self.description = self.description.or(other.description);
        self.publisher = self.publisher.or(other.publisher);
        self.year = self.year.or(other.year);
        self.language = self.language.or(other.language);
        self.isbn = self.isbn.or(other.isbn);
        self.asin = self.asin.or(other.asin);
        self
    }

    /// Cut to sizes that are fine to send in a list: files can say anything.
    pub fn within_reason(mut self) -> Details {
        fn list<T>(values: &mut Vec<T>, text: impl Fn(&mut T) -> &mut String) {
            values.truncate(MOST);
            for value in values {
                shorten(text(value), LONGEST);
            }
        }
        shorten(&mut self.title, LONGEST);
        list(&mut self.authors, |a| a);
        list(&mut self.narrators, |n| n);
        list(&mut self.genres, |g| g);
        list(&mut self.series, |s| &mut s.name);
        let numbers = self.series.iter_mut().map(|s| &mut s.number);
        let others = [
            &mut self.subtitle,
            &mut self.publisher,
            &mut self.language,
            &mut self.isbn,
            &mut self.asin,
        ];
        for text in numbers.chain(others).flatten() {
            shorten(text, LONGEST);
        }
        if let Some(description) = &mut self.description {
            shorten(description, LONGEST_DESCRIPTION);
        }
        self
    }

    /// With the edits on top. Fails when one isn't a detail or has a wrong type.
    pub fn with(&self, edits: &Edits) -> Result<Details> {
        let Value::Object(mut all) = serde_json::to_value(self)? else {
            bail!("details are an object");
        };
        all.extend(edits.clone());
        let details: Details = serde_json::from_value(Value::Object(all))?;
        if details.title.trim().is_empty() {
            bail!("a book needs a title");
        }
        if edits
            .keys()
            .any(|k| details.part(k) != details.clone().within_reason().part(k))
        {
            bail!("one of those is too long");
        }
        Ok(details)
    }

    fn part(&self, key: &str) -> Option<Value> {
        serde_json::to_value(self).ok()?.get(key).cloned()
    }

    /// The details `self` has that differ from `other`, as edits to it.
    pub fn beyond(&self, other: &Details) -> Edits {
        let fields = |d: &Details| match serde_json::to_value(d) {
            Ok(Value::Object(fields)) => fields,
            _ => Map::new(),
        };
        let theirs = fields(other);
        let empty = |v: &Value| match v {
            Value::Null => true,
            Value::Array(list) => list.is_empty(),
            Value::String(text) => text.is_empty(),
            _ => false,
        };
        fields(self)
            .into_iter()
            .filter(|(key, value)| !empty(value) && theirs.get(key) != Some(value))
            .collect()
    }

    /// What titles are sorted by: no leading article.
    pub fn sort_title(&self) -> String {
        let title = self.title.to_lowercase();
        let rest = ["the ", "a ", "an "]
            .iter()
            .find_map(|a| title.strip_prefix(a));
        rest.unwrap_or(&title).trim().to_owned()
    }

    /// What the same book in another format shares at least one of.
    pub fn keys(&self) -> Vec<String> {
        let id = |kind, id: &Option<String>| id.as_ref().map(|id| format!("{kind} {id}"));
        let title = Some(title_key(&self.title)).filter(|t| !t.is_empty());
        let title = title.map(|t| format!("title {t}"));
        [id("isbn", &self.isbn), id("asin", &self.asin), title]
            .into_iter()
            .flatten()
            .collect()
    }

    /// Whether this is the same book, in another format.
    pub fn same_book(&self, other: &Details) -> bool {
        let same = |a: &Option<String>, b: &Option<String>| a.is_some() && a == b;
        if same(&self.isbn, &other.isbn) || same(&self.asin, &other.asin) {
            return true;
        }
        let (ours, theirs) = (title_key(&self.title), title_key(&other.title));
        !ours.is_empty()
            && ours == theirs
            && self
                .authors
                .iter()
                .any(|a| other.authors.iter().any(|b| same_person(a, b)))
    }
}

/// A title without its subtitle, article, "(Unabridged)" and punctuation.
fn title_key(title: &str) -> String {
    let main = title.split([':', '(', '[']).next().unwrap_or_default();
    let main = if main.trim().is_empty() { title } else { main };
    let words = letters(main);
    let rest = ["the ", "a ", "an "]
        .iter()
        .find_map(|a| words.strip_prefix(a));
    rest.unwrap_or(&words).to_owned()
}

pub fn letters(text: &str) -> String {
    let spaced: String = text
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    spaced.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "J. R. R. Tolkien" is "John Ronald Reuel Tolkien" and "Tolkien, J.R.R.".
fn same_person(a: &str, b: &str) -> bool {
    let parts = |name: &str| {
        let name = match name.split_once(',') {
            Some((last, first)) => format!("{first} {last}"),
            None => name.to_owned(),
        };
        let name = letters(&name);
        let last = name.rsplit(' ').next().unwrap_or_default().to_owned();
        (name.chars().next(), last)
    };
    let (a, b) = (parts(a), parts(b));
    a.0.is_some() && a == b
}

/// Splits "A, B & C" into people.
pub fn people(text: &str) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for group in text.replace(" and ", ";").split([';', '&', '/', '\0']) {
        let pieces: Vec<&str> = group.split(',').map(str::trim).collect();
        // "Stoker, Bram" is one person; "Bram Stoker, Jane Doe" are two.
        if let [last, first] = pieces[..]
            && (!last.contains(' ') || !first.contains(' '))
            && !last.is_empty()
            && !first.is_empty()
        {
            names.push(format!("{first} {last}"));
        } else {
            names.extend(pieces.into_iter().map(str::to_owned));
        }
    }
    let mut seen = HashSet::new();
    names.retain(|n| !n.is_empty() && seen.insert(n.to_lowercase()));
    names
}

/// Reads "Discworld #5" or "Discworld".
pub fn series(text: &str) -> Option<Series> {
    let (name, number) = match text.rsplit_once('#') {
        Some((name, number)) => (name, Some(number.trim().to_owned())),
        None => (text, None),
    };
    let name = name.trim().trim_end_matches(',').to_owned();
    let number = number.filter(|n| !n.is_empty());
    (!name.is_empty()).then_some(Series { name, number })
}

pub fn year(text: &str) -> Option<i32> {
    let year: String = text
        .trim()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    year.parse().ok().filter(|y| (1000..=2999).contains(y))
}

/// An ISBN's digits, if it is one.
pub fn isbn(text: &str) -> Option<String> {
    let lower = text.to_lowercase();
    let text = lower.trim_start_matches("urn:").trim_start_matches("isbn:");
    let digits: String = text
        .chars()
        .filter(|c| !matches!(c, '-' | ' '))
        .collect::<String>()
        .to_uppercase();
    let (body, check) = digits.split_at_checked(digits.len().checked_sub(1)?)?;
    let valid = body.bytes().all(|b| b.is_ascii_digit())
        && check.bytes().all(|b| b.is_ascii_digit() || b == b'X');
    (valid && matches!(digits.len(), 10 | 13)).then_some(digits)
}

/// The text of a description that may be HTML.
pub fn plain_text(text: &str) -> Option<String> {
    let mut end = text.len().min(LONGEST_DESCRIPTION);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = if text.contains('<') || text.contains('&') {
        let mut plain = String::new();
        for piece in html::pieces(&text[..end]) {
            match piece {
                Piece::Text(text) => plain.push_str(&unescape(text)),
                Piece::Open(tag) if tag.name.eq_ignore_ascii_case("br") => plain.push('\n'),
                Piece::Close("p" | "div" | "P" | "DIV") => plain.push_str("\n\n"),
                _ => {}
            }
        }
        plain
    } else {
        text[..end].replace("\r\n", "\n")
    };
    let mut paragraphs: Vec<String> = Vec::new();
    let mut new = true;
    for line in text.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            new = true;
        } else if new || paragraphs.is_empty() {
            paragraphs.push(line);
            new = false;
        } else if let Some(last) = paragraphs.last_mut() {
            last.push('\n');
            last.push_str(&line);
        }
    }
    (!paragraphs.is_empty()).then(|| paragraphs.join("\n\n"))
}

/// What the folders say: `Title` or `Series/05 - Title`, as `organize` makes
/// them, and Audiobookshelf's `Author/Title` and `Author/Series/Title`, with the
/// title as `1 - Title`, `Vol. 1 - Title`, `(1994) - Title` or
/// `Title {Narrator}`. `path` is in the library.
pub fn from_path(path: &Path, is_file: bool) -> Details {
    let named = if is_file {
        path.with_extension("")
    } else {
        path.to_owned()
    };
    let parts: Vec<String> = named
        .iter()
        .map(|p| p.to_string_lossy().replace('_', " ").trim().to_owned())
        .collect();
    let Some((title, folders)) = parts.split_last() else {
        return Details::default();
    };
    let mut details = Details::default();
    let mut title = title.as_str();
    if let Some((before, narrators)) = title.split_once('{')
        && let Some(narrators) = narrators.trim_end().strip_suffix('}')
    {
        details.narrators = people(narrators);
        title = before.trim_end();
    }
    // A file named "Title - Author", as Calibre does, next to its folders.
    let numbered = |title: &str| {
        let number = title.split_once(" - ").map(|(number, _)| number);
        number.is_some_and(|n| {
            (1..=6).contains(&n.len())
                && year(n).is_none()
                && n.starts_with(|c: char| c.is_ascii_digit())
                && n.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
    };
    // Books are only numbered in a series.
    let in_series = folders.len() == 1 && numbered(title);
    if let Some(author) = folders.first().filter(|_| !in_series) {
        details.authors = people(author);
        let ending = format!(" - {author}");
        title = title.strip_suffix(ending.as_str()).unwrap_or(title);
    }
    let series_name = match folders {
        [series] if in_series => Some(series),
        [_, series] => Some(series),
        _ => None,
    };
    while let Some((first, rest)) = title.split_once(" - ").or_else(|| {
        // "1. Title"
        let (first, rest) = title.split_once(". ")?;
        first
            .bytes()
            .all(|b| b.is_ascii_digit())
            .then_some((first, rest))
    }) {
        let first = first.trim();
        let bare = first.trim_start_matches('(').trim_end_matches(')');
        let lower = first.to_lowercase();
        let number = ["volume", "vol.", "vol", "book"]
            .iter()
            .find_map(|w| lower.strip_prefix(w))
            .unwrap_or(&lower)
            .trim();
        let numeric = !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit() || c == '.')
            && number.starts_with(|c: char| c.is_ascii_digit());
        if bare.len() == 4 && details.year.is_none() && year(bare).is_some() {
            details.year = year(bare);
        } else if let Some(name) = series_name
            && numeric
            && details.series.is_empty()
        {
            let short = number.trim_start_matches('0');
            let whole = if short.is_empty() || short.starts_with('.') {
                "0"
            } else {
                ""
            };
            let number = Some(format!("{whole}{short}"));
            details.series = vec![Series {
                name: name.clone(),
                number,
            }];
        } else {
            break;
        }
        title = rest.trim();
    }
    if details.series.is_empty()
        && let Some(name) = series_name
    {
        details.series = vec![Series {
            name: name.clone(),
            number: None,
        }];
    }
    // Calibre's folders end in its id.
    if let Some((before, id)) = title.rsplit_once(" (")
        && let Some(id) = id.strip_suffix(')')
        && id.bytes().all(|b| b.is_ascii_digit())
    {
        if id.len() == 4 && details.year.is_none() {
            details.year = year(id);
        }
        title = before;
    }
    title.clone_into(&mut details.title);
    details
}

/// Audiobookshelf's `metadata.json`.
pub fn from_json(text: &str) -> Option<Details> {
    let json: Value = serde_json::from_str(text).ok()?;
    let one = |key: &str| {
        let text = json.get(key)?.as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    let list = |key: &str| -> Vec<String> {
        let values = json.get(key).and_then(Value::as_array);
        let texts = values.into_iter().flatten().filter_map(Value::as_str);
        texts.map(str::to_owned).collect()
    };
    Some(Details {
        title: one("title").unwrap_or_default(),
        subtitle: one("subtitle"),
        authors: list("authors"),
        narrators: list("narrators"),
        series: list("series").iter().filter_map(|s| series(s)).collect(),
        description: one("description").and_then(|d| plain_text(&d)),
        publisher: one("publisher"),
        year: one("publishedYear").and_then(|y| year(&y)),
        language: one("language"),
        genres: list("genres"),
        isbn: one("isbn").and_then(|i| isbn(&i)),
        asin: one("asin"),
    })
}

/// Orders names so that "2" comes before "10".
pub fn natural(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (a.peek().copied(), b.peek().copied()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let digits = |chars: &mut std::iter::Peekable<std::str::Chars>| {
                    let mut text = String::new();
                    while let Some(c) = chars.next_if(char::is_ascii_digit) {
                        text.push(c);
                    }
                    text.trim_start_matches('0').to_owned()
                };
                let (x, y) = (digits(&mut a), digits(&mut b));
                let order = x.len().cmp(&y.len()).then_with(|| x.cmp(&y));
                if order.is_ne() {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                let order = x.to_lowercase().cmp(y.to_lowercase());
                if order.is_ne() {
                    return order;
                }
                a.next();
                b.next();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn folders_name_the_book() {
        let read = |path: &str| from_path(Path::new(path), false);
        let book = read("Bram Stoker/Dracula");
        assert_eq!(
            (book.title.as_str(), &book.authors[..]),
            ("Dracula", &["Bram Stoker".into()][..])
        );
        let book = read(
            "Terry Goodkind/Sword of Truth/Vol. 1 - 1994 - Wizards First Rule {Sam Tsoutsouvas}",
        );
        assert_eq!(book.title, "Wizards First Rule");
        assert_eq!(book.year, Some(1994));
        assert_eq!(book.narrators, ["Sam Tsoutsouvas"]);
        let series = Series {
            name: "Sword of Truth".into(),
            number: Some("1".into()),
        };
        assert_eq!(book.series, [series]);
        assert_eq!(
            read("A/S/02. Second").series[0].number.as_deref(),
            Some("2")
        );
        let book = read("Discworld/05 - Sourcery");
        assert_eq!((book.title.as_str(), book.authors.len()), ("Sourcery", 0));
        assert_eq!(book.series[0].number.as_deref(), Some("5"));
        assert_eq!(
            read("Terry Pratchett/1988 - Sourcery").authors,
            ["Terry Pratchett"]
        );
        assert_eq!(read("A/Dune - Messiah").title, "Dune - Messiah");
        assert_eq!(read("A/Emma (123)").title, "Emma");
        let file = from_path(
            Path::new("Jane Austen/Emma (12)/Emma - Jane Austen.epub"),
            true,
        );
        assert_eq!(file.title, "Emma");
        assert_eq!(from_path(Path::new("Emma.m4b"), true).title, "Emma");
        assert_eq!(read("").title, "");
    }

    #[test]
    fn people_are_told_apart() {
        assert_eq!(people("Stoker, Bram"), ["Bram Stoker"]);
        assert_eq!(people("Bram Stoker, Jane Doe"), ["Bram Stoker", "Jane Doe"]);
        assert_eq!(
            people("A One; B Two & C Three and A One"),
            ["A One", "B Two", "C Three"]
        );
        assert!(people(" ").is_empty());
    }

    #[test]
    fn the_same_book_is_recognized_in_another_format() {
        let book = |title: &str, author: &str| Details {
            title: title.into(),
            authors: vec![author.into()],
            ..Details::default()
        };
        let tolkien = book("The Hobbit", "J. R. R. Tolkien");
        assert!(tolkien.same_book(&book("Hobbit: There and Back Again", "Tolkien, J.R.R.")));
        assert!(tolkien.same_book(&book(
            "The Hobbit (Unabridged)",
            "John Ronald Reuel Tolkien"
        )));
        assert!(!tolkien.same_book(&book("The Hobbit", "Someone Else")));
        assert!(!tolkien.same_book(&book("The Two Towers", "J. R. R. Tolkien")));
        assert!(!Details::default().same_book(&Details::default()));
    }

    #[test]
    fn edits_go_on_top_and_are_checked() {
        let book = Details {
            title: "Emma".into(),
            year: Some(1815),
            ..Details::default()
        };
        let edits = |v: Value| v.as_object().unwrap().clone();
        let changed = book
            .with(&edits(json!({"title": "Emma!", "year": null})))
            .unwrap();
        assert_eq!((changed.title.as_str(), changed.year), ("Emma!", None));
        assert_eq!(changed.beyond(&book), edits(json!({"title": "Emma!"})));
        for bad in [
            json!({"title": ""}),
            json!({"year": "x"}),
            json!({"tilte": "x"}),
        ] {
            assert!(book.with(&edits(bad)).is_err());
        }
    }

    #[test]
    fn descriptions_lose_their_markup() {
        let html = "<p>One &amp; two.</p><p>Three<br/>four.</p>";
        assert_eq!(plain_text(html).unwrap(), "One & two.\n\nThree\nfour.");
        assert_eq!(plain_text("a\r\n\r\n\r\nb").unwrap(), "a\n\nb");
        assert_eq!(plain_text("<p> </p>"), None);
    }

    #[test]
    fn small_things_are_read() {
        assert_eq!(isbn("urn:isbn:978-0-14-143984-6").unwrap(), "9780141439846");
        assert_eq!(isbn("080442957X").unwrap(), "080442957X");
        for bad in ["", "é", "calibre:12", "1234567890123456"] {
            assert_eq!(isbn(bad), None, "{bad}");
        }
        assert_eq!(series("Discworld #5").unwrap().number.as_deref(), Some("5"));
        assert_eq!(natural("Part 2", "Part 10"), Ordering::Less);
        assert_eq!(natural("a01", "A1"), Ordering::Equal);
        let json = r#"{"title":"Emma","series":["Austen #4"],"publishedYear":"1815","isbn":null}"#;
        let book = from_json(json).unwrap();
        assert_eq!(
            (book.year, book.series[0].name.as_str()),
            (Some(1815), "Austen")
        );
    }
}
