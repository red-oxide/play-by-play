// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! What the API sends and takes, and what a scan finds. Times are RFC 3339,
//! places in audio are seconds from the start of the book.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

/// What a book is: from its files, unless someone changed it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Details {
    pub title: String,
    pub subtitle: Option<String>,
    pub authors: Vec<String>,
    pub narrators: Vec<String>,
    pub series: Vec<Series>,
    /// Plain text; paragraphs are separated by an empty line.
    pub description: Option<String>,
    pub publisher: Option<String>,
    pub year: Option<i32>,
    pub language: Option<String>,
    pub genres: Vec<String>,
    pub isbn: Option<String>,
    pub asin: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Series {
    pub name: String,
    /// Text, as some are `1.5` or `1-3`.
    #[serde(default)]
    pub number: Option<String>,
}

/// Changes to a book's details: fields left out stay as they are, and null goes
/// back to what the files say. For the API's description; the server works with
/// the JSON itself, to tell the two apart.
#[derive(ToSchema)]
#[allow(dead_code)]
pub struct DetailsChange {
    title: Option<String>,
    subtitle: Option<String>,
    authors: Option<Vec<String>>,
    narrators: Option<Vec<String>>,
    series: Option<Vec<Series>>,
    description: Option<String>,
    publisher: Option<String>,
    year: Option<i32>,
    language: Option<String>,
    genres: Option<Vec<String>>,
    isbn: Option<String>,
    asin: Option<String>,
}

/// A chapter lasts until the next one starts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Chapter {
    pub title: String,
    pub start: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    Audio,
    Text,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Audio => "audio",
            Format::Text => "text",
        }
    }
}

/// A book in a list.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct BookSummary {
    pub id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub authors: Vec<String>,
    pub narrators: Vec<String>,
    pub series: Vec<Series>,
    pub genres: Vec<String>,
    pub year: Option<i32>,
    /// Seconds of audio; null without an audiobook.
    pub duration: Option<f64>,
    /// `epub`, `pdf` and so on; null without an ebook.
    pub text_type: Option<String>,
    /// Changes with the cover, so clients can cache by it. Null without one.
    pub cover: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub added: Timestamp,
    /// Goes up with every change; see `/changes`.
    pub seq: i64,
}

/// How far a reader is in a book.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReadingStatus {
    /// Never started, or its progress was deleted.
    Unread,
    Reading,
    Finished,
}

/// Books that belong together, in reading order.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct SeriesGroup {
    pub name: String,
    /// Everyone who wrote one of its books.
    pub authors: Vec<String>,
    pub books: Vec<SeriesBook>,
    /// How many of them you finished.
    pub finished: usize,
    /// The book to go on with: the one you're in, or else the next unread one. Null
    /// once you finished them all.
    pub next: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct SeriesBook {
    /// Its number in this series.
    pub number: Option<String>,
    /// How far you are in it.
    pub status: ReadingStatus,
    pub book: BookSummary,
}

/// An author or narrator, with their books by title.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Person {
    /// As most of their books spell it.
    pub name: String,
    /// Last name first, which they're sorted by.
    pub sort_name: String,
    pub books: Vec<BookSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Genre {
    pub name: String,
    /// How many books are in it.
    pub books: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Book {
    pub id: String,
    pub details: Details,
    /// Which details were changed by hand, by a lookup or by an import, and so
    /// no longer follow the files.
    pub edited: Vec<String>,
    pub audio: Option<Audio>,
    pub text: Option<Text>,
    pub cover: Option<String>,
    /// How places in the audio and the text are matched. Null unless the book
    /// has both and the text's length is known.
    pub matched_by: Option<MatchedBy>,
    pub progress: Option<Progress>,
    #[schema(value_type = String, format = DateTime)]
    pub added: Timestamp,
    pub seq: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Audio {
    pub duration: f64,
    pub files: Vec<AudioFile>,
    pub chapters: Vec<Chapter>,
}

/// One file, at `/books/{id}/audio/{index}`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct AudioFile {
    pub index: usize,
    pub name: String,
    pub mime: String,
    pub size: u64,
    /// Where in the book it starts.
    pub start: f64,
    pub duration: f64,
}

/// An ebook, at `/books/{id}/text`.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Text {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    /// The table of contents, for EPUBs.
    pub contents: Vec<TextHeading>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct TextHeading {
    pub title: String,
    /// 0 for the outermost.
    pub depth: usize,
    /// The file in the EPUB, with a `#fragment` if it starts partway in.
    pub href: String,
    /// How far into the whole text it is, from 0 to 1.
    pub total: f64,
}

/// A place in the text. Its fields are those of a Readium Locator: `href`,
/// `progression` and `totalProgression`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, ToSchema)]
#[serde(default)]
pub struct TextPlace {
    /// The file in the EPUB, as in its contents. Null for other types.
    pub href: Option<String>,
    /// How far into that file, from 0 to 1.
    pub progression: Option<f64>,
    /// How far into the whole text, from 0 to 1. Needed when `href` is null,
    /// and worked out by the server otherwise.
    pub total: Option<f64>,
    /// Anything the client wants back as it was, such as a full locator or CFI.
    /// Null in places the server worked out.
    #[schema(value_type = Option<Object>)]
    pub locator: Option<serde_json::Value>,
}

impl TextPlace {
    /// Whether it's more than a place could need. These are kept, many times over.
    pub fn is_too_long(&self) -> bool {
        self.href.as_ref().is_some_and(|h| h.len() > 4096)
            || self
                .locator
                .as_ref()
                .is_some_and(|l| l.to_string().len() > 16 * 1024)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchedBy {
    /// Chapters of the audio were found in the table of contents, or someone
    /// matched places by hand. Usually within a page or so.
    Chapters,
    /// Only by how far through the book it is: expect to be pages off.
    Length,
}

/// Where a reader is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Progress {
    pub book: String,
    /// Which of the two the reader was last in. That place is exact; the other
    /// is worked out from it.
    pub format: Format,
    /// Null without an audiobook, or when it can't be worked out.
    pub audio: Option<f64>,
    /// Null without an ebook, or when it can't be worked out.
    pub text: Option<TextPlace>,
    /// From 0 to 1, in the format it was last in.
    pub fraction: f64,
    #[schema(value_type = String, format = DateTime)]
    pub started: Timestamp,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub finished: Option<Timestamp>,
    /// When the reader was there.
    #[schema(value_type = String, format = DateTime)]
    pub at: Timestamp,
    /// The device that said so.
    pub device: String,
    pub seq: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ProgressUpdate {
    /// When the reader was there, on the device's clock: not when it's sent, if
    /// that's later. Now when left out.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub at: Option<Timestamp>,
    /// Seconds into the audiobook. Send this or `text`.
    pub audio: Option<f64>,
    pub text: Option<TextPlace>,
    /// Left out, a book is finished once it gets to the end, and stays so.
    pub finished: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ProgressResult {
    /// False when another device was at the book later than this update says, so
    /// it was ignored. `progress` is then that device's.
    pub accepted: bool,
    pub progress: Progress,
}

/// A place a reader left by jumping, changing device, or coming back later.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PastPlace {
    #[schema(value_type = String, format = DateTime)]
    pub at: Timestamp,
    pub device: String,
    pub audio: Option<f64>,
    pub text: Option<TextPlace>,
}

/// The same place in both formats.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Place {
    pub audio: f64,
    pub text: TextPlace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationKind {
    #[default]
    Bookmark,
    /// Has an end.
    Highlight,
}

/// A bookmark or a highlight. Its places are in both formats, as in `Progress`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Annotation {
    pub id: String,
    pub book: String,
    pub kind: AnnotationKind,
    pub audio: Option<f64>,
    pub text: Option<TextPlace>,
    /// Where a highlight ends.
    pub end_audio: Option<f64>,
    pub end_text: Option<TextPlace>,
    /// The highlighted words.
    pub quote: Option<String>,
    pub note: Option<String>,
    /// Whatever the client calls it.
    pub color: Option<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created: Timestamp,
    #[schema(value_type = String, format = DateTime)]
    pub changed: Timestamp,
    pub seq: i64,
}

/// All of an annotation: what's left out is taken to be empty.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct AnnotationUpdate {
    pub book: String,
    #[serde(default)]
    pub kind: AnnotationKind,
    /// Seconds into the audiobook. Send this or `text`.
    pub audio: Option<f64>,
    pub text: Option<TextPlace>,
    /// Where a highlight ends, in the same format.
    pub end_audio: Option<f64>,
    pub end_text: Option<TextPlace>,
    pub quote: Option<String>,
    pub note: Option<String>,
    pub color: Option<String>,
    /// Kept as it is when left out.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub created: Option<Timestamp>,
    /// When it was made or changed on the device. Now when left out.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub changed: Option<Timestamp>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct AnnotationResult {
    /// False when another device changed it later, and `annotation` is then that.
    pub accepted: bool,
    pub annotation: Annotation,
}

/// A list of books someone made.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Collection {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub owner: String,
    /// Whether everyone sees it. Admins can change shared ones too.
    pub shared: bool,
    /// Ids of books, in order. Can have some whose files are missing now.
    pub books: Vec<String>,
    #[schema(value_type = String, format = DateTime)]
    pub created: Timestamp,
    #[schema(value_type = String, format = DateTime)]
    pub changed: Timestamp,
    pub seq: i64,
}

/// A collection with its books, in its order.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct CollectionBooks {
    pub collection: Collection,
    pub books: Vec<BookSummary>,
}

/// All of a collection: what's left out is taken to be empty.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct CollectionUpdate {
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub shared: bool,
    pub books: Vec<String>,
    /// When it was made or changed on the device. Now when left out.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub changed: Option<Timestamp>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct CollectionResult {
    /// False when it was changed later elsewhere, and `collection` is then that.
    pub accepted: bool,
    pub collection: Collection,
}

/// A time someone listened or read.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, ToSchema)]
pub struct Session {
    pub id: String,
    pub book: String,
    pub format: Format,
    #[schema(value_type = String, format = DateTime)]
    pub started: Timestamp,
    #[schema(value_type = String, format = DateTime)]
    pub ended: Timestamp,
    pub seconds: f64,
    pub device: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct SessionUpdate {
    pub book: String,
    pub format: Format,
    #[schema(value_type = String, format = DateTime)]
    pub started: Timestamp,
    /// When it ended, or how far it has got.
    #[schema(value_type = String, format = DateTime)]
    pub ended: Timestamp,
    /// How long they listened or read in that time, without pauses. By the clock,
    /// whatever the speed.
    pub seconds: f64,
}

/// Time is in seconds.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Stats {
    pub listening: f64,
    pub reading: f64,
    pub sessions: usize,
    /// Books finished.
    pub finished: usize,
    /// Days in a row up to today, whatever dates were asked for.
    pub streak: usize,
    pub longest_streak: usize,
    /// The days with any, in order. A session counts for the day it started.
    pub days: Vec<DayTime>,
    /// The books with the most time first.
    pub books: Vec<BookTime>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct DayTime {
    /// Such as `2027-01-01`.
    pub date: String,
    pub listening: f64,
    pub reading: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct BookTime {
    pub book: String,
    pub title: String,
    pub listening: f64,
    pub reading: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Changes {
    pub books: Vec<BookSummary>,
    /// Books that are gone, or whose files are.
    pub removed: Vec<String>,
    pub progress: Vec<Progress>,
    /// Books whose progress was deleted.
    pub cleared: Vec<String>,
    pub annotations: Vec<Annotation>,
    /// Annotations that were deleted.
    pub removed_annotations: Vec<String>,
    /// Your own collections, and shared ones.
    pub collections: Vec<Collection>,
    /// Collections that were deleted, or aren't shared with you any more.
    pub removed_collections: Vec<String>,
    /// Ask again with this.
    pub next: i64,
    /// Whether there's more to ask for right away.
    pub more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Me {
    pub user: String,
    pub admin: bool,
    pub device: String,
    /// Whether you can add books.
    pub uploads: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Device {
    pub id: i64,
    pub name: String,
    pub user: String,
    #[schema(value_type = String, format = DateTime)]
    pub created: Timestamp,
    #[schema(value_type = Option<String>, format = DateTime)]
    pub seen: Option<Timestamp>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct NewDevice {
    pub name: String,
    pub user: String,
    /// Sent as `Authorization: Bearer …`. It can't be shown again.
    pub token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PairRequest {
    /// What to call the device.
    pub name: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct PairStart {
    /// To show, for someone to approve.
    pub code: String,
    /// To ask for the result with; keep it secret.
    pub poll_id: String,
    /// Seconds until the code stops working.
    pub expires_in: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Pairing {
    pub code: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct Approval {
    /// Whose device it is. Can be left out on a server with one user.
    #[serde(default)]
    pub user: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct Status {
    pub version: String,
    pub books: usize,
    pub audiobooks: usize,
    pub ebooks: usize,
    pub both: usize,
    pub users: Vec<String>,
    /// Those of them who are.
    pub admins: Vec<String>,
    pub scanning: bool,
    /// When the last scan ended.
    #[schema(value_type = Option<String>, format = DateTime)]
    pub scanned: Option<Timestamp>,
    /// What the last scan couldn't read.
    pub problems: Vec<String>,
}

/// A book to add. Its files are sent next, one by one.
#[derive(Clone, Debug, Default, Serialize, Deserialize, ToSchema)]
pub struct UploadRequest {
    /// The audio files, ebook, cover and metadata of one book.
    pub files: Vec<UploadFileRequest>,
    /// What the files don't say, or have wrong. A title is needed for audio in
    /// several files without one.
    #[serde(default)]
    #[schema(value_type = Option<DetailsChange>)]
    pub details: serde_json::Map<String, serde_json::Value>,
    /// The book this is the other format of. When left out, it's put with one that
    /// has the same title and author.
    #[serde(default)]
    pub book: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct UploadFileRequest {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Upload {
    pub id: String,
    pub files: Vec<UploadFile>,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct UploadFile {
    /// Can differ from what was sent, where that isn't a safe name.
    pub name: String,
    pub size: u64,
    /// How many bytes of it are here, to go on from.
    pub received: u64,
}

/// A book as Audible or Open Library knows it.
#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct Candidate {
    pub source: Source,
    /// An ASIN, or an Open Library work such as `OL85892W`.
    pub id: String,
    pub details: Details,
    pub cover: Option<String>,
    /// Seconds, rounded to the minute by Audible.
    pub duration: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Audible,
    OpenLibrary,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct MatchRequest {
    pub source: Source,
    pub id: String,
    /// Take its cover too.
    #[serde(default)]
    pub cover: bool,
    /// Take its chapter names and times too (Audible only). Refused when the
    /// recording's length differs, as they'd be in the wrong places.
    #[serde(default)]
    pub chapters: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct MergeRequest {
    /// The book to take the other format from. It goes away.
    pub other: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, ToSchema)]
pub struct ErrorBody {
    pub error: String,
}

// What a scan finds, as stored with each edition.

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Scanned {
    pub details: Details,
    /// The details only its folders say, which moving it would lose.
    pub from_folders: serde_json::Map<String, serde_json::Value>,
    pub cover: Option<Cover>,
    pub files: Vec<File>,
    pub duration: f64,
    pub chapters: Vec<Chapter>,
    pub text: Option<TextIndex>,
}

/// An image, or an audio file or EPUB with one in it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Cover {
    pub path: PathBuf,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct File {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
    pub start: f64,
    pub duration: f64,
}

/// Where an EPUB's files and headings are, in characters from the start. Spaces
/// don't count, as how many there are is up to the formatting.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TextIndex {
    pub documents: Vec<Document>,
    pub headings: Vec<Heading>,
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub href: String,
    pub start: u64,
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Heading {
    pub title: String,
    pub depth: usize,
    pub href: String,
    pub start: u64,
}

impl TextIndex {
    /// Finds a file by its href, however the client wrote it: readers disagree
    /// on a leading slash and on whether it's relative to the package.
    fn document(&self, href: &str) -> Option<&Document> {
        let href = href.split('#').next().unwrap_or_default();
        let href = crate::epub::decode(href.trim_start_matches('/'));
        let exact = self.documents.iter().find(|d| d.href == href);
        exact.or_else(|| {
            let end = format!("/{href}");
            let mut found = self.documents.iter().filter(|d| d.href.ends_with(&end));
            found
                .next()
                .filter(|_| !href.is_empty() && found.next().is_none())
        })
    }

    /// Characters from the start, for a place. None when it's not in this text.
    #[allow(clippy::cast_precision_loss)]
    pub fn offset(&self, place: &TextPlace) -> Option<f64> {
        match &place.href {
            Some(href) => {
                let document = self.document(href)?;
                let into = place.progression.unwrap_or(0.0).clamp(0.0, 1.0);
                Some(document.start as f64 + into * document.length as f64)
            }
            None => Some(place.total?.clamp(0.0, 1.0) * self.length as f64),
        }
    }

    #[allow(clippy::cast_precision_loss)]
    pub fn place(&self, offset: f64) -> TextPlace {
        let offset = offset.clamp(0.0, self.length as f64);
        // The last one that starts by then and has any text.
        let document = self
            .documents
            .iter()
            .rfind(|d| d.start as f64 <= offset && d.length > 0)
            .or(self.documents.first());
        let total = Some(offset / (self.length as f64).max(1.0));
        let Some(document) = document else {
            return TextPlace {
                total,
                ..TextPlace::default()
            };
        };
        let into = (offset - document.start as f64) / (document.length as f64).max(1.0);
        TextPlace {
            href: Some(document.href.clone()),
            progression: Some(into.clamp(0.0, 1.0)),
            total,
            locator: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn index() -> TextIndex {
        let document = |href: &str, start, length| Document {
            href: href.into(),
            start,
            length,
        };
        TextIndex {
            documents: vec![
                document("OEBPS/cover.xhtml", 0, 0),
                document("OEBPS/one.xhtml", 0, 100),
                document("OEBPS/two.xhtml", 100, 300),
            ],
            headings: Vec::new(),
            length: 400,
        }
    }

    #[test]
    fn places_survive_the_round_trip() {
        let index = index();
        let place = index.place(175.0);
        assert_eq!(place.href.as_deref(), Some("OEBPS/two.xhtml"));
        assert_eq!(place.progression, Some(0.25));
        assert_eq!(index.offset(&place), Some(175.0));
        assert_eq!(index.place(0.0).href.as_deref(), Some("OEBPS/one.xhtml"));
        assert_eq!(index.place(9e9).total, Some(1.0));
    }

    #[test]
    fn hrefs_are_found_however_they_are_written() {
        let index = index();
        for href in ["OEBPS/two.xhtml", "/OEBPS/two.xhtml#p4", "two.xhtml"] {
            let place = TextPlace {
                href: Some(href.into()),
                ..TextPlace::default()
            };
            assert_eq!(index.offset(&place), Some(100.0), "{href}");
        }
        for href in ["three.xhtml", "", "#p4"] {
            let place = TextPlace {
                href: Some(href.into()),
                ..TextPlace::default()
            };
            assert_eq!(index.offset(&place), None, "{href}");
        }
    }
}
