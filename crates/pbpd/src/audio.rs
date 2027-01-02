// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Reads audio files: length, tags, chapters and the cover.

use std::{
    collections::HashMap,
    io::{BufReader, Read, Seek},
    panic::{AssertUnwindSafe, catch_unwind},
    path::Path,
    time::Duration,
};

use anyhow::{Context, Result};
use lofty::{
    config::ParseOptions,
    file::{AudioFile, TaggedFileExt},
    flac::FlacFile,
    mpeg::MpegFile,
    ogg::{OggPictureStorage, OpusFile, VorbisFile, tag::VorbisComments},
    probe::Probe,
};

use crate::{
    details::{self, isbn, people, plain_text, year},
    model::{Chapter, Details, Series},
};

/// The most chapters to keep.
pub const MOST_CHAPTERS: usize = 10_000;

/// The type of an audio file by its extension; None for anything else.
pub fn mime(path: &Path) -> Option<&'static str> {
    Some(match extension(path).as_str() {
        "m4b" | "m4a" | "mp4" => "audio/mp4",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "aac" => "audio/aac",
        "wav" => "audio/wav",
        _ => return None,
    })
}

pub fn extension(path: &Path) -> String {
    let extension = path.extension().unwrap_or_default();
    extension.to_string_lossy().to_lowercase()
}

#[derive(Default)]
pub struct Info {
    pub duration: f64,
    pub tags: Tags,
    pub chapters: Vec<Chapter>,
    pub has_cover: bool,
}

/// Values by key, as the file's format names them, in upper case.
#[derive(Default)]
pub struct Tags(HashMap<String, Vec<String>>);

impl Tags {
    fn add(&mut self, key: &str, value: &str) {
        let values = self.0.entry(key.to_uppercase()).or_default();
        let parts = value.split('\0').map(str::trim).filter(|v| !v.is_empty());
        values.extend(parts.map(str::to_owned));
    }

    /// The values of the first of these keys that has any.
    fn all(&self, keys: &[&str]) -> &[String] {
        let found = keys.iter().filter_map(|k| self.0.get(*k));
        found
            .into_iter()
            .find(|v| !v.is_empty())
            .map_or(&[], Vec::as_slice)
    }

    fn one(&self, keys: &[&str]) -> Option<&str> {
        self.all(keys).first().map(String::as_str)
    }

    pub fn title(&self) -> Option<&str> {
        self.one(&["©NAM", "TIT2", "TITLE"])
    }

    /// Disc and track.
    pub fn track(&self) -> Option<(u32, u32)> {
        let number = |keys: &[&str]| -> Option<u32> {
            self.one(keys)?.split('/').next()?.trim().parse().ok()
        };
        let disc = number(&["DISK", "TPOS", "DISCNUMBER"]).unwrap_or(0);
        Some((disc, number(&["TRKN", "TRCK", "TRACKNUMBER"])?))
    }

    pub fn details(&self) -> Details {
        let joined = |keys: &[&str]| -> Vec<String> {
            self.all(keys).iter().flat_map(|v| people(v)).collect()
        };
        let authors = joined(&[
            "AART",
            "TPE2",
            "ALBUMARTIST",
            "ALBUM ARTIST",
            "AUTHOR",
            "©ART",
            "TPE1",
            "ARTIST",
        ]);
        let mut narrators = joined(&["©NRT", "NARRATOR", "NARRATEDBY", "TCOM", "©WRT", "COMPOSER"]);
        if narrators == authors {
            narrators.clear();
        }
        let owned = |keys: &[&str]| self.one(keys).map(str::to_owned);
        let number = owned(&["SERIES-PART", "SERIESPART", "MVIN", "©MVI", "MOVEMENT"]);
        let series = match self.one(&["SERIES", "MVNM", "©MVN", "MOVEMENTNAME"]) {
            Some(name) => vec![Series {
                name: name.to_owned(),
                number,
            }],
            // Other things are kept here too, but only a series has a number.
            None => self
                .one(&["GRP1", "TIT1", "©GRP", "GROUPING"])
                .filter(|text| text.contains('#'))
                .and_then(details::series)
                .into_iter()
                .collect(),
        };
        let description = self.one(&[
            "LDES",
            "DESC",
            "©DES",
            "DESCRIPTION",
            "SYNOPSIS",
            "TDES",
            "COMM",
            "©CMT",
            "COMMENT",
        ]);
        let genres = self.all(&["©GEN", "TCON", "GENRE"]);
        let genres = genres.iter().flat_map(|g| g.split([';', '/', ',']));
        Details {
            title: owned(&["©ALB", "TALB", "ALBUM"])
                .or_else(|| self.title().map(str::to_owned))
                .unwrap_or_default(),
            subtitle: owned(&["SUBTITLE", "TIT3", "©ST3"]),
            authors,
            narrators,
            series,
            description: description.and_then(plain_text),
            publisher: owned(&["PUBLISHER", "TPUB", "©PUB", "LABEL"]),
            year: self
                .one(&["©DAY", "TDRC", "TDRL", "TYER", "DATE", "YEAR"])
                .and_then(year),
            language: owned(&["LANGUAGE", "TLAN", "LANG"]),
            genres: genres
                .map(|g| g.trim().to_owned())
                .filter(|g| !g.is_empty())
                .collect(),
            isbn: self.one(&["ISBN"]).and_then(isbn),
            asin: owned(&["ASIN", "AUDIBLE_ASIN", "CDEK"]),
        }
    }
}

fn seconds(duration: Duration) -> f64 {
    duration.as_secs_f64()
}

/// Reads everything about a file but its sound.
/// Runs a parser. Some of them panic over files that are damaged, such as one that
/// says a second has no parts; that's a problem with the file like any other.
fn careful<T>(parse: impl FnOnce() -> Result<T>) -> Result<T> {
    let parsed = catch_unwind(AssertUnwindSafe(parse));
    parsed.unwrap_or_else(|_| anyhow::bail!("it's damaged"))
}

/// `extension` says what it is.
pub fn read(file: impl Read + Seek, extension: &str) -> Result<Info> {
    careful(|| read_any(file, extension))
}

fn read_any(file: impl Read + Seek, extension: &str) -> Result<Info> {
    let mut file = BufReader::new(file);
    let mut info = match extension {
        "m4b" | "m4a" | "mp4" => read_mp4(&mut file),
        "mp3" => read_mp3(&mut file),
        "flac" | "ogg" | "oga" | "opus" => read_vorbis(&mut file, extension),
        _ => {
            let file = Probe::new(&mut file).guess_file_type()?.read()?;
            Ok(Info {
                duration: seconds(file.properties().duration()),
                ..Info::default()
            })
        }
    }?;
    let duration = info.duration;
    info.chapters.retain(|c| (0.0..duration).contains(&c.start));
    info.chapters.truncate(MOST_CHAPTERS);
    info.chapters.sort_by(|a, b| a.start.total_cmp(&b.start));
    // A hundred days: a length that's wrong would put every place out.
    if !(duration > 0.0 && duration < 8_640_000.0) {
        anyhow::bail!("it has no sound, or its length can't be read");
    }
    Ok(info)
}

fn read_mp4(file: &mut (impl Read + Seek)) -> Result<Info> {
    // Only whether there is a cover matters here, not the image.
    let config = mp4ameta::ReadConfig {
        read_image_data: false,
        ..mp4ameta::ReadConfig::DEFAULT
    };
    let file = mp4ameta::Tag::read_with(file, &config)?;
    let mut tags = Tags::default();
    for (ident, text) in file.userdata.strings() {
        let key = ident.to_string();
        tags.add(key.rsplit(':').next().unwrap_or(&key), text);
    }
    for genre in file.userdata.genres() {
        if tags.all(&["©GEN"]).iter().all(|g| g != genre) {
            tags.add("©gen", genre);
        }
    }
    if let (Some(track), _) = file.userdata.track() {
        tags.add("trkn", &track.to_string());
    }
    if let (Some(disc), _) = file.userdata.disc() {
        tags.add("disk", &disc.to_string());
    }
    let chapters = file.userdata.chapters().iter().map(|c| Chapter {
        title: c.title.trim().to_owned(),
        start: seconds(c.start),
    });
    Ok(Info {
        duration: seconds(file.duration()),
        chapters: chapters.collect(),
        has_cover: file.userdata.artworks().next().is_some(),
        tags,
    })
}

fn read_mp3(mut file: &mut (impl Read + Seek)) -> Result<Info> {
    let options = ParseOptions::new().read_tags(false);
    let sound = MpegFile::read_from(&mut file, options)?;
    let mut info = Info {
        duration: seconds(sound.properties().duration()),
        ..Info::default()
    };
    file.rewind()?;
    let tag = match id3::Tag::read_from2(&mut file) {
        Ok(tag) => tag,
        Err(e) if matches!(e.kind, id3::ErrorKind::NoTag) => return Ok(info),
        // What could be read before the damage is still good.
        Err(e) => e.partial_tag.unwrap_or_default(),
    };
    for frame in tag.frames() {
        if let Some(text) = frame.content().text() {
            info.tags.add(frame.id(), text);
        }
    }
    for text in tag.extended_texts() {
        info.tags.add(&text.description, &text.value);
    }
    for comment in tag.comments() {
        info.tags.add("COMM", &comment.text);
    }
    info.chapters = tag
        .chapters()
        .map(|c| Chapter {
            title: c
                .frames
                .iter()
                .find(|f| f.id() == "TIT2")
                .and_then(|f| f.content().text())
                .unwrap_or_default()
                .trim_matches('\0')
                .to_owned(),
            start: f64::from(c.start_time) / 1000.0,
        })
        .collect();
    info.has_cover = tag.pictures().next().is_some();
    Ok(info)
}

/// `00:01:02.500`
fn clock(text: &str) -> Option<f64> {
    let mut total = 0.0;
    for part in text.split(':') {
        total = total * 60.0 + part.trim().parse::<f64>().ok().filter(|p| *p >= 0.0)?;
    }
    Some(total)
}

fn read_vorbis(file: &mut (impl Read + Seek), extension: &str) -> Result<Info> {
    let options = ParseOptions::new();
    let mut info = Info::default();
    let mut comments = |comments: &VorbisComments| {
        for (key, value) in comments.items() {
            info.tags.add(key, value);
        }
        info.has_cover |= !comments.pictures().is_empty();
    };
    let duration = match extension {
        "flac" => {
            let flac = FlacFile::read_from(file, options)?;
            if let Some(found) = flac.vorbis_comments() {
                comments(found);
            }
            info.has_cover |= !flac.pictures().is_empty();
            flac.properties().duration()
        }
        "opus" => {
            let opus = OpusFile::read_from(file, options)?;
            comments(opus.vorbis_comments());
            opus.properties().duration()
        }
        // An .ogg can hold either.
        _ => match VorbisFile::read_from(file, options) {
            Ok(vorbis) => {
                comments(vorbis.vorbis_comments());
                vorbis.properties().duration()
            }
            Err(_) => {
                file.rewind()?;
                let opus = OpusFile::read_from(file, options)?;
                comments(opus.vorbis_comments());
                opus.properties().duration()
            }
        },
    };
    info.duration = seconds(duration);
    for (key, values) in &info.tags.0 {
        // CHAPTER001=00:00:00.000 and CHAPTER001NAME=Title
        if let Some(number) = key.strip_prefix("CHAPTER")
            && number.bytes().all(|b| b.is_ascii_digit())
            && let Some(start) = values.first().and_then(|v| clock(v))
        {
            let name = info.tags.one(&[&format!("{key}NAME")]).unwrap_or_default();
            info.chapters.push(Chapter {
                title: name.to_owned(),
                start,
            });
        }
    }
    Ok(info)
}

/// The cover inside a file.
pub fn cover(file: impl Read + Seek, extension: &str) -> Result<Vec<u8>> {
    careful(|| cover_of(file, extension))
}

fn cover_of(file: impl Read + Seek, extension: &str) -> Result<Vec<u8>> {
    let mut file = BufReader::new(file);
    let image = match extension {
        "m4b" | "m4a" | "mp4" => {
            let file = mp4ameta::Tag::read_from(&mut file)?;
            file.userdata.artwork().map(|image| image.data.to_vec())
        }
        "mp3" => {
            let tag = id3::Tag::read_from2(&mut file)?;
            let front = tag
                .pictures()
                .find(|p| p.picture_type == id3::frame::PictureType::CoverFront);
            front.or(tag.pictures().next()).map(|p| p.data.clone())
        }
        _ => {
            let file = Probe::new(&mut file).guess_file_type()?.read()?;
            let mut pictures = file.tags().iter().flat_map(|t| t.pictures());
            pictures.next().map(|p| p.data().to_vec())
        }
    };
    image.context("it has no cover")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[(&str, &str)]) -> Tags {
        let mut tags = Tags::default();
        for (key, value) in list {
            tags.add(key, value);
        }
        tags
    }

    #[test]
    fn tags_become_details() {
        let found = tags(&[
            ("TALB", "Emma"),
            ("TIT2", "Chapter 1"),
            ("TPE1", "Jane Austen"),
            ("TCOM", "Some Reader"),
            ("TDRC", "1815-12-23"),
            ("Series", "Austen"),
            ("series-part", "4"),
            ("TCON", "Classics; Romance"),
            ("TPOS", "1/2"),
            ("TRCK", "3/10"),
        ]);
        let book = found.details();
        assert_eq!(book.title, "Emma");
        assert_eq!(book.authors, ["Jane Austen"]);
        assert_eq!(book.narrators, ["Some Reader"]);
        assert_eq!(book.year, Some(1815));
        assert_eq!(book.series[0].number.as_deref(), Some("4"));
        assert_eq!(book.genres, ["Classics", "Romance"]);
        assert_eq!(found.track(), Some((1, 3)));
    }

    #[test]
    fn an_author_who_is_also_the_composer_isnt_the_narrator() {
        let book = tags(&[
            ("©ART", "Jane Austen"),
            ("©wrt", "Jane Austen"),
            ("©grp", "Austen #4"),
        ]);
        let book = book.details();
        assert!(book.narrators.is_empty());
        assert_eq!(book.series[0].name, "Austen");
    }

    #[test]
    fn clocks_are_read() {
        assert_eq!(clock("01:02:03.5"), Some(3723.5));
        assert_eq!(clock("nope"), None);
        assert_eq!(clock("-1:00"), None);
    }

    /// Real files, made by ffmpeg out of the same tags.
    #[test]
    fn every_type_says_the_same() {
        for (extension, has_cover) in [
            ("m4b", true),
            ("mp3", true),
            ("flac", true),
            ("ogg", false),
            ("opus", false),
        ] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/book");
            let path = path.with_extension(extension);
            let file = || std::fs::File::open(&path).unwrap();
            let info = read(file(), extension).unwrap();
            assert!(
                (info.duration - 0.6).abs() < 0.2,
                "{extension}: {}",
                info.duration
            );
            let details = info.tags.details();
            assert_eq!(details.title, "Made Up", "{extension}");
            assert_eq!(details.authors, ["Ann Author"], "{extension}");
            assert_eq!(details.narrators, ["Bob Reader"], "{extension}");
            assert_eq!(details.genres, ["Novel"], "{extension}");
            assert_eq!(details.year, Some(2026), "{extension}");
            // ffmpeg doesn't write them to these.
            if !matches!(extension, "flac" | "ogg") {
                let chapters: Vec<_> = info.chapters.iter().map(|c| c.title.as_str()).collect();
                assert_eq!(chapters, ["Opening", "Chapter Two"], "{extension}");
                assert!((info.chapters[1].start - 0.3).abs() < 0.1, "{extension}");
            }
            assert_eq!(info.has_cover, has_cover, "{extension}");
            assert_eq!(cover(file(), extension).is_ok(), has_cover, "{extension}");
            // Cut off anywhere, it's read or it isn't.
            let whole = std::fs::read(&path).unwrap();
            for end in (0..whole.len()).step_by(whole.len() / 50) {
                let part = || std::io::Cursor::new(&whole[..end]);
                let _ = (read(part(), extension), cover(part(), extension));
            }
        }
    }
}
