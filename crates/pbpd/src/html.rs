// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Goes through HTML and XHTML, a piece at a time.
//!
//! Only the text and a few attributes matter here, so this builds no tree and
//! checks no nesting. That keeps it linear, whatever a book has in it: parsers
//! that do what browsers do take a time that grows with the square of how deep
//! tags are nested.

/// A piece of a document.
#[derive(Debug, PartialEq)]
pub enum Piece<'a> {
    /// Between tags, with entities as they're written.
    Text(&'a str),
    Open(Tag<'a>),
    Close(&'a str),
}

#[derive(Debug, PartialEq)]
pub struct Tag<'a> {
    pub name: &'a str,
    attributes: &'a str,
    /// Written as `<br/>`.
    pub empty: bool,
}

impl<'a> Tag<'a> {
    /// Its attributes, with their values as they're written.
    pub fn attributes(&self) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a> {
        let mut rest = self.attributes;
        std::iter::from_fn(move || {
            rest = rest.trim_start_matches(|c: char| c.is_whitespace() || c == '/' || c == '=');
            let end = rest.find(|c: char| c.is_whitespace() || c == '=' || c == '/');
            let (name, after) = rest.split_at(end.unwrap_or(rest.len()));
            if name.is_empty() {
                return None;
            }
            rest = after.trim_start();
            let Some(value) = rest.strip_prefix('=') else {
                return Some((name, ""));
            };
            let value = value.trim_start();
            let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''));
            let (value, after) = match quote {
                Some(quote) => value[1..].split_once(quote).unwrap_or((&value[1..], "")),
                None => value.split_at(value.find(char::is_whitespace).unwrap_or(value.len())),
            };
            rest = after;
            Some((name, value))
        })
    }
}

/// The pieces of a document, in order. Comments, declarations, and what's in
/// scripts and styles are left out.
pub struct Pieces<'a> {
    rest: &'a str,
}

pub fn pieces(text: &str) -> Pieces<'_> {
    Pieces { rest: text }
}

fn is_raw(name: &str) -> bool {
    name.eq_ignore_ascii_case("script") || name.eq_ignore_ascii_case("style")
}

impl<'a> Pieces<'a> {
    /// Takes everything up to `end`, and `end`.
    fn past(&mut self, end: &str) -> &'a str {
        let (before, after) = self.rest.split_once(end).unwrap_or((self.rest, ""));
        self.rest = after;
        before
    }

    /// The end of a tag: the first `>` that isn't in quotes, as long as those are
    /// closed before the next tag.
    fn tag_end(&self) -> usize {
        let bytes = self.rest.as_bytes();
        let plain = self.rest.find('>').unwrap_or(bytes.len());
        if !bytes[..plain].iter().any(|b| matches!(b, b'"' | b'\'')) {
            return plain;
        }
        let mut quote = None;
        for (at, &byte) in bytes.iter().enumerate() {
            match (quote, byte) {
                (None, b'>') => return at,
                (None, b'"' | b'\'') => quote = Some(byte),
                (Some(open), _) if open == byte => quote = None,
                // Somebody forgot a quote.
                (Some(_), b'<') => return plain,
                _ => {}
            }
        }
        plain
    }
}

impl<'a> Iterator for Pieces<'a> {
    type Item = Piece<'a>;

    fn next(&mut self) -> Option<Piece<'a>> {
        loop {
            if self.rest.is_empty() {
                return None;
            }
            let Some(tag) = self.rest.strip_prefix('<') else {
                let end = self.rest.find('<').unwrap_or(self.rest.len());
                let (text, rest) = self.rest.split_at(end);
                self.rest = rest;
                return Some(Piece::Text(text));
            };
            if tag.starts_with("!--") {
                self.past("-->");
                continue;
            }
            if let Some(data) = tag.strip_prefix("![CDATA[") {
                self.rest = data;
                return Some(Piece::Text(self.past("]]>")));
            }
            if tag.starts_with(['!', '?']) {
                self.past(">");
                continue;
            }
            let closing = tag.starts_with('/');
            let start = tag.strip_prefix('/').unwrap_or(tag);
            if !start.starts_with(|c: char| c.is_ascii_alphabetic()) {
                // Not a tag, as in "a < b".
                self.rest = tag;
                return Some(Piece::Text("<"));
            }
            self.rest = start;
            let (inside, after) = self.rest.split_at(self.tag_end());
            self.rest = after.strip_prefix('>').unwrap_or(after);
            let name = inside.find(|c: char| c.is_whitespace() || c == '/');
            let (name, attributes) = inside.split_at(name.unwrap_or(inside.len()));
            // `<dc:title>` is a title.
            let name = name.rsplit(':').next().unwrap_or(name);
            if closing {
                return Some(Piece::Close(name));
            }
            let empty = attributes.ends_with('/');
            if is_raw(name) && !empty {
                // Up to where it's closed, whatever looks like a tag in it.
                let mut left = self.rest;
                loop {
                    let Some(at) = left.find("</") else {
                        self.rest = "";
                        break;
                    };
                    left = &left[at..];
                    let called = left[2..].get(..name.len());
                    if called.is_some_and(|c| c.eq_ignore_ascii_case(name)) {
                        self.rest = left;
                        break;
                    }
                    left = &left[2..];
                }
            }
            return Some(Piece::Open(Tag {
                name,
                attributes,
                empty,
            }));
        }
    }
}

/// The entities books use, other than numbers.
const NAMED: [(&str, char); 23] = [
    ("amp", '&'),
    ("lt", '<'),
    ("gt", '>'),
    ("quot", '"'),
    ("apos", '\''),
    ("nbsp", '\u{a0}'),
    ("mdash", '—'),
    ("ndash", '–'),
    ("hellip", '…'),
    ("lsquo", '‘'),
    ("rsquo", '’'),
    ("ldquo", '“'),
    ("rdquo", '”'),
    ("copy", '©'),
    ("shy", '\u{ad}'),
    ("eacute", 'é'),
    ("egrave", 'è'),
    ("agrave", 'à'),
    ("ccedil", 'ç'),
    ("ouml", 'ö'),
    ("uuml", 'ü'),
    ("auml", 'ä'),
    ("ntilde", 'ñ'),
];

/// The character an entity stands for, if it's one that books use.
fn entity(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let hex = number.strip_prefix(['x', 'X']);
        let code = match hex {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(code.ok()?).filter(|c| *c != '\0');
    }
    let known = NAMED.iter().find(|(known, _)| *known == name);
    known.map(|(_, character)| *character)
}

/// Text with its entities replaced. Ones that aren't known stay as they are.
pub fn unescape(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.bytes().take(12).position(|b| b == b';');
        match end.and_then(|end| Some((entity(&rest[1..end])?, end))) {
            Some((character, end)) => {
                plain.push(character);
                rest = &rest[end + 1..];
            }
            None => {
                plain.push('&');
                rest = &rest[1..];
            }
        }
    }
    plain.push_str(rest);
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(html: &str) -> String {
        let all = pieces(html).filter_map(|p| match p {
            Piece::Text(text) => Some(text),
            _ => None,
        });
        unescape(&all.collect::<String>())
    }

    #[test]
    fn only_text_is_left() {
        for (html, left) in [
            ("<p>One <b>two</b></p>", "One two"),
            ("a < b && c > d", "a < b && c > d"),
            ("<a title='x > y'>z</a>", "z"),
            ("<a title=\"forgot>z</a><b>y", "zy"),
            ("<!-- <p> --><!DOCTYPE html><?xml x?>z", "z"),
            ("<![CDATA[a <b> c]]>", "a <b> c"),
            (
                "<style>p > a {}</style>x<SCRIPT>if (a</b) '</p>'</script >y",
                "xy",
            ),
            ("<script/>x", "x"),
            ("<title/>x", "x"),
            ("&lt;&#65;&#x42;&#0;&nope;&amp", "<AB&#0;&nope;&amp"),
            ("<script>never closed", ""),
            ("<", "<"),
            ("</", "</"),
            ("<é>", "<é>"),
        ] {
            assert_eq!(text(html), left, "{html}");
        }
    }

    #[test]
    fn attributes_are_read_however_they_are_quoted() {
        let html = "<a  ID = 'one' name=two\n checked data-x=\"a 'b' c\" href=/x/y/>";
        let Some(Piece::Open(tag)) = pieces(html).next() else {
            panic!("it's a tag");
        };
        assert!(tag.empty);
        let all: Vec<_> = tag.attributes().collect();
        assert_eq!(
            all[..4],
            [
                ("ID", "one"),
                ("name", "two"),
                ("checked", ""),
                ("data-x", "a 'b' c")
            ]
        );
    }

    #[test]
    fn depth_costs_nothing() {
        let deep = "<div>".repeat(1_000_000) + "x";
        assert_eq!(text(&deep), "x");
        let quotes = "<a x='".repeat(100_000);
        assert!(pieces(&quotes).count() > 0);
        let scripts = "<script></x".repeat(100_000);
        assert!(pieces(&scripts).count() > 0);
    }
}
