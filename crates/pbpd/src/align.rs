// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Matches places in an audiobook with places in its text.
//!
//! The chapters of the audio are found in the table of contents, and places in
//! between are worked out from how far into the chapter they are. Narrators keep
//! a fairly even pace within a chapter, so that's usually within a page.
//! Places a reader matched by hand are kept to exactly.

use serde::{Deserialize, Serialize};

use crate::model::{Chapter, MatchedBy, TextIndex};

/// Points that are the same place, as seconds and characters, both going up.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Alignment {
    points: Vec<(f64, f64)>,
    pub matched_by: MatchedBy,
}

/// How far apart, as a share of the book, a chapter may be in the audio and in
/// the text. Forewords, notes and samples of the next book shift them a bit.
const MOST_APART: f64 = 0.25;

/// The most pairs of a chapter and a heading to compare, as it takes memory for
/// each. Two thousand of both is more than any real book has.
const MOST_PAIRS: usize = 4_000_000;

impl Alignment {
    /// None without a length on both sides. `by_hand` are places readers matched,
    /// oldest first.
    #[allow(clippy::cast_precision_loss)]
    pub fn new(
        duration: f64,
        chapters: &[Chapter],
        index: &TextIndex,
        by_hand: &[(f64, f64)],
    ) -> Option<Alignment> {
        let length = index.length as f64;
        if duration <= 0.0 || length <= 0.0 {
            return None;
        }
        let mut points: Vec<(f64, f64)> = Vec::new();
        for (c, h) in matches(duration, chapters, index) {
            let audio_end = chapters.get(c + 1).map_or(duration, |next| next.start);
            let heading = &index.headings[h];
            // Sections inside a chapter are part of it.
            let text_end = index.headings[h + 1..]
                .iter()
                .find(|next| next.depth <= heading.depth && next.start > heading.start)
                .map_or(length, |next| next.start as f64);
            let start = (chapters[c].start, heading.start as f64);
            // A part runs over the chapters in it, which have starts of their own.
            while points
                .last()
                .is_some_and(|p| p.0 > start.0 || p.1 > start.1)
            {
                points.pop();
            }
            points.push(start);
            points.push((audio_end, text_end));
        }
        for &(seconds, offset) in by_hand {
            let (seconds, offset) = (seconds.clamp(0.0, duration), offset.clamp(0.0, length));
            points.retain(|p| (p.0 < seconds && p.1 < offset) || (p.0 > seconds && p.1 > offset));
            let at = points.partition_point(|p| p.0 < seconds);
            points.insert(at, (seconds, offset));
        }
        let matched_by = if points.is_empty() {
            MatchedBy::Length
        } else {
            MatchedBy::Chapters
        };
        if points.first().is_none_or(|p| p.0 > 0.0 && p.1 > 0.0) {
            points.insert(0, (0.0, 0.0));
        }
        if points.last().is_none_or(|p| p.0 < duration && p.1 < length) {
            points.push((duration, length));
        }
        points.dedup();
        Some(Alignment { points, matched_by })
    }

    /// Characters into the text, for seconds into the audio.
    pub fn to_text(&self, seconds: f64) -> f64 {
        along(self.points.iter().copied(), seconds)
    }

    /// Seconds into the audio, for characters into the text.
    pub fn to_audio(&self, offset: f64) -> f64 {
        along(self.points.iter().map(|&(a, t)| (t, a)), offset)
    }
}

/// The value at `x` on the line through the points, and the nearest end outside.
fn along(mut points: impl Iterator<Item = (f64, f64)>, x: f64) -> f64 {
    let Some(mut before) = points.next() else {
        return 0.0;
    };
    if x <= before.0 {
        return before.1;
    }
    for after in points {
        if x < after.0 {
            return before.1 + (x - before.0) / (after.0 - before.0) * (after.1 - before.1);
        }
        before = after;
    }
    before.1
}

/// What a chapter's title says, without the ways of writing it.
#[derive(Debug, Default, PartialEq)]
struct Name {
    number: Option<u32>,
    part: bool,
    words: Vec<String>,
}

const SMALL: [&str; 20] = [
    "zero",
    "one",
    "two",
    "three",
    "four",
    "five",
    "six",
    "seven",
    "eight",
    "nine",
    "ten",
    "eleven",
    "twelve",
    "thirteen",
    "fourteen",
    "fifteen",
    "sixteen",
    "seventeen",
    "eighteen",
    "nineteen",
];
const TENS: [&str; 8] = [
    "twenty", "thirty", "forty", "fifty", "sixty", "seventy", "eighty", "ninety",
];

fn position(list: &[&str], word: &str) -> Option<u32> {
    let at = list.iter().position(|w| *w == word)?;
    u32::try_from(at).ok()
}

fn roman(word: &str) -> Option<u32> {
    let value = |c| match c {
        'i' => Some(1),
        'v' => Some(5),
        'x' => Some(10),
        'l' => Some(50),
        'c' => Some(100),
        _ => None,
    };
    let digits: Option<Vec<u32>> = word.chars().map(value).collect();
    let digits = digits.filter(|d| (1..=9).contains(&d.len()))?;
    let mut total = 0;
    for (i, &digit) in digits.iter().enumerate() {
        if digits.get(i + 1).is_some_and(|&next| next > digit) {
            total -= i64::from(digit);
        } else {
            total += i64::from(digit);
        }
    }
    u32::try_from(total).ok()
}

fn name(title: &str) -> Name {
    let lower = title.to_lowercase();
    // "I." and "I: The Start" number a chapter; "I Am Born" doesn't.
    let first = lower.trim_start();
    let first_end = first
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(first.len());
    let first_stands_alone = matches!(
        first[first_end..].chars().next(),
        None | Some('.' | ':' | ')' | '-' | '–' | '—')
    );
    let cleaned: String = lower
        .chars()
        .filter(|c| !matches!(c, '\'' | '’'))
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let mut words = cleaned.split_whitespace().peekable();
    let mut name = Name::default();
    let mut said_chapter = false;
    if let Some(&word) = words.peek() {
        name.part = matches!(word, "part" | "book" | "volume");
        said_chapter = name.part || matches!(word, "chapter" | "ch");
        if said_chapter {
            words.next();
        }
    }
    if let Some(&word) = words.peek() {
        let number = if let Ok(number) = word.parse() {
            Some(number)
        } else if let Some(number) = position(&SMALL, word) {
            Some(number)
        } else if let Some(tens) = position(&TENS, word) {
            Some((tens + 2) * 10)
        } else if said_chapter || first_stands_alone {
            roman(word)
        } else {
            None
        };
        // "One Fine Day" isn't chapter 1, "One" and "One: A Fine Day" are.
        let counts = said_chapter || first_stands_alone || word.parse::<u32>().is_ok();
        if let Some(mut number) = number.filter(|_| counts) {
            words.next();
            if position(&TENS, word).is_some()
                && let Some(ones) = words.peek().and_then(|w| position(&SMALL[..10], w))
                && ones > 0
            {
                number += ones;
                words.next();
            }
            name.number = Some(number);
        }
    }
    name.words = words.map(str::to_owned).collect();
    name
}

/// How alike two names are; 0 when they're not the same chapter.
#[allow(clippy::cast_precision_loss)]
fn likeness(a: &Name, b: &Name) -> f64 {
    if a.part != b.part {
        return 0.0;
    }
    let shared = a.words.iter().filter(|w| b.words.contains(w)).count();
    let most = a.words.len().max(b.words.len());
    let words = if most == 0 {
        0.0
    } else {
        shared as f64 / most as f64
    };
    match (a.number, b.number) {
        (Some(x), Some(y)) if x == y => 1.5 + words,
        (Some(_), Some(_)) => 0.0,
        _ if words >= 0.5 => 2.0 * words,
        _ => 0.0,
    }
}

/// Pairs of a chapter and a heading, both in order, that are the most alike
/// together.
#[allow(clippy::cast_precision_loss)]
fn matches(duration: f64, chapters: &[Chapter], index: &TextIndex) -> Vec<(usize, usize)> {
    let headings = &index.headings;
    if chapters.len().saturating_mul(headings.len()) > MOST_PAIRS {
        return Vec::new();
    }
    let audio: Vec<Name> = chapters.iter().map(|c| name(&c.title)).collect();
    let text: Vec<Name> = headings.iter().map(|h| name(&h.title)).collect();
    let score = |c: usize, h: usize| {
        let like = likeness(&audio[c], &text[h]);
        let apart = chapters[c].start / duration - headings[h].start as f64 / index.length as f64;
        if like == 0.0 || apart.abs() > MOST_APART {
            return 0.0;
        }
        // Numbers start over in each part of some books: prefer the nearest.
        (like - 3.0 * apart.abs()).max(0.0)
    };
    // best[c][h]: the best total using chapters from c and headings from h on.
    let mut best = vec![vec![0.0_f64; headings.len() + 1]; chapters.len() + 1];
    for c in (0..chapters.len()).rev() {
        for h in (0..headings.len()).rev() {
            let both = score(c, h);
            let with = if both > 0.0 {
                both + best[c + 1][h + 1]
            } else {
                0.0
            };
            best[c][h] = with.max(best[c + 1][h]).max(best[c][h + 1]);
        }
    }
    let (mut c, mut h, mut pairs) = (0, 0, Vec::new());
    while c < chapters.len() && h < headings.len() {
        let total = best[c][h];
        if total <= 0.0 {
            break;
        }
        if total <= best[c + 1][h] {
            c += 1;
        } else if total <= best[c][h + 1] {
            h += 1;
        } else {
            pairs.push((c, h));
            c += 1;
            h += 1;
        }
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Document, Heading};

    fn chapters(list: &[(&str, f64)]) -> Vec<Chapter> {
        let chapter = |&(title, start): &(&str, f64)| Chapter {
            title: title.to_owned(),
            start,
        };
        list.iter().map(chapter).collect()
    }

    fn index(length: u64, list: &[(&str, usize, u64)]) -> TextIndex {
        let heading = |&(title, depth, start): &(&str, usize, u64)| Heading {
            title: title.to_owned(),
            depth,
            href: "a.xhtml".to_owned(),
            start,
        };
        TextIndex {
            documents: vec![Document {
                href: "a.xhtml".into(),
                start: 0,
                length,
            }],
            headings: list.iter().map(heading).collect(),
            length,
        }
    }

    fn near(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "{a} is not {b}");
    }

    #[test]
    fn numbers_are_read_however_they_are_written() {
        for title in [
            "Chapter 21",
            "21.",
            "Chapter Twenty-One",
            "XXI",
            "CHAPTER XXI.",
            "ch 21",
        ] {
            assert_eq!(name(title).number, Some(21), "{title}");
            assert!(name(title).words.is_empty(), "{title}");
        }
        assert_eq!(name("IX: The End").number, Some(9));
        assert_eq!(name("One: A Fine Day").number, Some(1));
        for title in [
            "I Am Born",
            "One Fine Day",
            "Civil War",
            "",
            "—",
            "Opening Credits",
        ] {
            assert_eq!(name(title).number, None, "{title}");
        }
        assert!(name("Part Two").part && name("Part Two").number == Some(2));
    }

    #[test]
    fn chapters_line_up_past_front_and_back_matter() {
        // 100 s of credits, two chapters read at different speeds, and a sample
        // at the back of the text.
        let audio = chapters(&[
            ("Opening Credits", 0.0),
            ("Chapter 1", 100.0),
            ("Chapter 2", 1100.0),
        ]);
        let text = index(
            12_000,
            &[
                ("Foreword", 0, 0),
                ("I. The Road", 0, 1000),
                ("A section", 1, 2000),
                ("II. The Inn", 0, 5000),
                ("A Sample of the Sequel", 0, 11_000),
            ],
        );
        let map = Alignment::new(2100.0, &audio, &text, &[]).unwrap();
        assert_eq!(map.matched_by, MatchedBy::Chapters);
        near(map.to_text(100.0), 1000.0);
        near(map.to_text(600.0), 3000.0);
        near(map.to_text(1100.0), 5000.0);
        // The end of the audio is the end of the story, not of the file.
        near(map.to_text(2100.0), 11_000.0);
        near(map.to_audio(11_500.0), 2100.0);
        for seconds in [0.0, 50.0, 333.0, 1500.0, 2100.0] {
            near(map.to_audio(map.to_text(seconds)), seconds);
        }
    }

    #[test]
    fn chapters_that_start_over_in_each_part_stay_in_it() {
        let audio = chapters(&[
            ("Part One", 0.0),
            ("Chapter 1", 10.0),
            ("Chapter 2", 500.0),
            ("Part Two", 1000.0),
            ("Chapter 1", 1010.0),
            ("Chapter 2", 1500.0),
        ]);
        let text = index(
            2000,
            &[
                ("Part One", 0, 0),
                ("1", 1, 10),
                ("2", 1, 500),
                ("Part Two", 0, 1000),
                ("1", 1, 1010),
                ("2", 1, 1500),
            ],
        );
        let map = Alignment::new(2000.0, &audio, &text, &[]).unwrap();
        for at in [5.0, 250.0, 750.0, 1005.0, 1250.0, 1999.0] {
            near(map.to_text(at), at);
        }
    }

    #[test]
    fn without_chapters_in_common_it_goes_by_length() {
        let audio = chapters(&[("Track 01", 0.0), ("Track 02", 50.0)]);
        let text = index(1000, &[("The Road", 0, 100)]);
        let map = Alignment::new(100.0, &audio, &text, &[]).unwrap();
        assert_eq!(map.matched_by, MatchedBy::Length);
        near(map.to_text(25.0), 250.0);
        assert!(Alignment::new(100.0, &audio, &TextIndex::default(), &[]).is_none());
        assert!(Alignment::new(0.0, &audio, &text, &[]).is_none());
    }

    #[test]
    fn more_chapters_than_a_book_has_arent_compared() {
        let names: Vec<String> = (0..10_000).map(|i| format!("Chapter {i}")).collect();
        let audio: Vec<_> = names
            .iter()
            .zip(0_u32..)
            .map(|(n, i)| (n.as_str(), f64::from(i)))
            .collect();
        let text: Vec<_> = names
            .iter()
            .zip(0..)
            .map(|(n, i)| (n.as_str(), 0, i))
            .collect();
        let map = Alignment::new(10_000.0, &chapters(&audio), &index(10_000, &text), &[]).unwrap();
        assert_eq!(map.matched_by, MatchedBy::Length);
    }

    #[test]
    fn places_matched_by_hand_win() {
        let audio = chapters(&[("Chapter 1", 0.0), ("Chapter 2", 100.0)]);
        let text = index(1000, &[("Chapter 1", 0, 0), ("Chapter 2", 0, 500)]);
        // The second replaces the first, as it's later and they can't both be so.
        let map = Alignment::new(200.0, &audio, &text, &[(60.0, 200.0), (50.0, 400.0)]).unwrap();
        near(map.to_text(50.0), 400.0);
        near(map.to_text(25.0), 200.0);
        near(map.to_text(100.0), 500.0);
        // At the very start or end it doesn't break the rest.
        let map = Alignment::new(200.0, &[], &text, &[(0.0, 100.0), (200.0, 900.0)]).unwrap();
        near(map.to_text(0.0), 100.0);
        near(map.to_text(100.0), 500.0);
        near(map.to_audio(950.0), 200.0);
    }
}
