// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Looks books up: audiobooks on Audible, through Audnexus, and others on Open
//! Library. Only when an admin asks; nothing is sent during scans.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::Value;
use url::Url;

use crate::{
    details::{isbn, plain_text, year},
    model::{Candidate, Chapter, Details, Series, Source},
};

/// The largest cover to take, from anywhere.
pub const LARGEST_COVER: u64 = 20 * 1024 * 1024;
/// The largest answer to read from a service.
const LARGEST_ANSWER: u64 = 8 * 1024 * 1024;
/// Where covers come from, and what those pass on to. An answer could name any
/// address otherwise, such as one only this machine can reach.
const COVER_HOSTS: [&str; 4] = [
    "media-amazon.com",
    "ssl-images-amazon.com",
    "openlibrary.org",
    "archive.org",
];

const STORES: [(&str, &str); 10] = [
    ("us", "com"),
    ("ca", "ca"),
    ("uk", "co.uk"),
    ("au", "com.au"),
    ("fr", "fr"),
    ("de", "de"),
    ("jp", "co.jp"),
    ("it", "it"),
    ("in", "in"),
    ("es", "es"),
];

/// The ending of Audible's address in a region.
pub fn store(region: &str) -> Option<&'static str> {
    let found = STORES.iter().find(|(known, _)| *known == region);
    found.map(|(_, ending)| *ending)
}

pub struct Lookup {
    http: Client,
    audible: Url,
    audnexus: Url,
    open_library: Url,
    covers: Url,
    region: String,
}

pub struct Found {
    pub candidate: Candidate,
    /// With the length of the recording they're for, in seconds.
    pub chapters: Option<(f64, Vec<Chapter>)>,
}

/// Whether an address is at one of the hosts of covers, or under one.
fn has_covers(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    url.scheme() == "https"
        && COVER_HOSTS.iter().any(|known| {
            host.strip_suffix(known)
                .is_some_and(|under| under.is_empty() || under.ends_with('.'))
        })
}

/// Follows redirects within a host, and between those of covers.
fn redirects() -> Policy {
    Policy::custom(|attempt| {
        let same = attempt.previous().last().is_some_and(|last| {
            last.host_str() == attempt.url().host_str() && last.scheme() == attempt.url().scheme()
        });
        if attempt.previous().len() > 5 || !(same || has_covers(attempt.url())) {
            attempt.error("it was passed on to somewhere unexpected")
        } else {
            attempt.follow()
        }
    })
}

async fn body(mut response: Response, most: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() as u64 > most {
            bail!("the answer is too large");
        }
    }
    Ok(bytes)
}

fn names(json: &Value) -> Vec<String> {
    let people = json.as_array().into_iter().flatten();
    people
        .filter_map(|p| p["name"].as_str())
        .map(str::to_owned)
        .collect()
}

fn owned(json: &Value) -> Option<String> {
    let text = json.as_str().map(str::trim)?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// "Book 1" and "2, Dramatized" are 1 and 2.
fn number(position: &str) -> Option<String> {
    let start = position.find(|c: char| c.is_ascii_digit())?;
    let rest = &position[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    Some(rest[..end].trim_end_matches('.').to_owned())
}

fn from_audnexus(json: &Value) -> Option<Candidate> {
    let series = ["seriesPrimary", "seriesSecondary"]
        .iter()
        .filter_map(|key| {
            Some(Series {
                name: owned(&json[*key]["name"])?,
                number: json[*key]["position"].as_str().and_then(number),
            })
        });
    let genres = json["genres"].as_array().into_iter().flatten();
    let genres = genres
        .filter(|g| g["type"] == "genre")
        .filter_map(|g| owned(&g["name"]));
    let asin = owned(&json["asin"])?;
    Some(Candidate {
        source: Source::Audible,
        details: Details {
            title: owned(&json["title"])?,
            subtitle: owned(&json["subtitle"]),
            authors: names(&json["authors"]),
            narrators: names(&json["narrators"]),
            series: series.collect(),
            // `description` is a shortened one.
            description: json["summary"].as_str().and_then(plain_text),
            publisher: owned(&json["publisherName"]),
            year: json["releaseDate"].as_str().and_then(year),
            language: owned(&json["language"]),
            genres: genres.collect(),
            isbn: json["isbn"].as_str().and_then(isbn),
            asin: Some(asin.clone()),
        },
        id: asin,
        cover: owned(&json["image"]),
        duration: json["runtimeLengthMin"].as_f64().map(|m| m * 60.0),
    })
}

fn from_open_library(json: &Value, covers: &Url) -> Option<Candidate> {
    let list = |key: &str| -> Vec<String> {
        let all = json[key].as_array().into_iter().flatten();
        all.filter_map(owned).collect()
    };
    let cover = json["cover_i"].as_i64();
    // Of every edition there is, so it only says something when it's one.
    let language = Some(list("language")).filter(|l| l.len() == 1);
    Some(Candidate {
        source: Source::OpenLibrary,
        id: owned(&json["key"])?
            .trim_start_matches("/works/")
            .to_owned(),
        details: Details {
            title: owned(&json["title"])?,
            subtitle: owned(&json["subtitle"]),
            authors: list("author_name"),
            year: json["first_publish_year"]
                .as_i64()
                .and_then(|y| i32::try_from(y).ok()),
            // There can be hundreds.
            genres: list("subject").into_iter().take(5).collect(),
            language: language.and_then(|l| l.into_iter().next()),
            ..Details::default()
        },
        cover: cover.and_then(|id| Some(covers.join(&format!("b/id/{id}-L.jpg")).ok()?.into())),
        duration: None,
    })
}

const FIELDS: &str = "key,title,subtitle,author_name,first_publish_year,language,cover_i,subject";

fn is_asin(text: &str) -> bool {
    text.len() == 10
        && text
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
}

impl Lookup {
    pub fn new(region: &str) -> Result<Lookup> {
        let store = store(region).context("no such region")?;
        Ok(Lookup {
            http: Client::builder()
                .user_agent("play-by-play")
                .redirect(redirects())
                .timeout(Duration::from_secs(20))
                .build()?,
            audible: format!("https://api.audible.{store}/").parse()?,
            audnexus: "https://api.audnex.us/".parse()?,
            open_library: "https://openlibrary.org/".parse()?,
            covers: "https://covers.openlibrary.org/".parse()?,
            region: region.to_owned(),
        })
    }

    /// One that asks another server for everything, for tests.
    pub fn at(server: &Url) -> Result<Lookup> {
        let mut lookup = Self::new("us")?;
        for url in [
            &mut lookup.audible,
            &mut lookup.audnexus,
            &mut lookup.open_library,
            &mut lookup.covers,
        ] {
            *url = server.clone();
        }
        Ok(lookup)
    }

    /// None when there's no such thing.
    async fn get(&self, url: Url) -> Result<Option<Value>> {
        let host = url.host_str().unwrap_or_default().to_owned();
        let response = self
            .http
            .get(url)
            .send()
            .await
            .with_context(|| format!("asking {host}"))?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let response = response
            .error_for_status()
            .with_context(|| format!("asking {host}"))?;
        let json = body(response, LARGEST_ANSWER)
            .await
            .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?));
        Ok(Some(json.with_context(|| format!("the answer of {host}"))?))
    }

    async fn audible(&self, asin: &str) -> Result<Option<Candidate>> {
        let mut url = self.audnexus.join(&format!("books/{asin}"))?;
        url.query_pairs_mut().append_pair("region", &self.region);
        Ok(self.get(url).await?.as_ref().and_then(from_audnexus))
    }

    /// Books like this one. An audiobook with an ASIN is found by it.
    pub async fn search(&self, source: Source, like: &Details) -> Result<Vec<Candidate>> {
        let author = like.authors.first();
        match source {
            Source::Audible => {
                if let Some(asin) = like.asin.as_deref().filter(|a| is_asin(a))
                    && let Some(found) = self.audible(asin).await?
                {
                    return Ok(vec![found]);
                }
                let mut url = self.audible.join("1.0/catalog/products")?;
                url.query_pairs_mut()
                    .append_pair("num_results", "6")
                    .append_pair("products_sort_by", "Relevance")
                    .append_pair("title", &like.title)
                    .extend_pairs(author.map(|a| ("author", a)));
                let found = self.get(url).await?.unwrap_or_default();
                let mut candidates = Vec::new();
                for product in found["products"].as_array().into_iter().flatten() {
                    if let Some(asin) = product["asin"].as_str().filter(|a| is_asin(a)) {
                        // Audnexus doesn't have all of them.
                        candidates.extend(self.audible(asin).await?);
                    }
                }
                Ok(candidates)
            }
            Source::OpenLibrary => {
                let mut url = self.open_library.join("search.json")?;
                {
                    let mut query = url.query_pairs_mut();
                    query
                        .append_pair("fields", FIELDS)
                        .append_pair("limit", "6");
                    if let Some(isbn) = &like.isbn {
                        query.append_pair("isbn", isbn);
                    } else {
                        query.append_pair("title", &like.title);
                        query.extend_pairs(author.map(|a| ("author", a)));
                    }
                }
                let found = self.get(url).await?.unwrap_or_default();
                let works = found["docs"].as_array().into_iter().flatten();
                Ok(works
                    .filter_map(|w| from_open_library(w, &self.covers))
                    .collect())
            }
        }
    }

    /// Everything about one. None when there's no such thing.
    pub async fn find(&self, source: Source, id: &str, chapters: bool) -> Result<Option<Found>> {
        match source {
            Source::Audible => {
                if !is_asin(id) {
                    return Ok(None);
                }
                let Some(candidate) = self.audible(id).await? else {
                    return Ok(None);
                };
                let mut url = self.audnexus.join(&format!("books/{id}/chapters"))?;
                url.query_pairs_mut().append_pair("region", &self.region);
                let json = if chapters { self.get(url).await? } else { None };
                let chapters = json.and_then(|json| {
                    let length = json["runtimeLengthMs"].as_f64()? / 1000.0;
                    let list = json["chapters"].as_array()?.iter().filter_map(|c| {
                        Some(Chapter {
                            title: owned(&c["title"])?,
                            start: c["startOffsetMs"].as_f64()? / 1000.0,
                        })
                    });
                    Some((length, list.collect()))
                });
                Ok(Some(Found {
                    candidate,
                    chapters,
                }))
            }
            Source::OpenLibrary => {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric()) {
                    return Ok(None);
                }
                let mut url = self.open_library.join("search.json")?;
                url.query_pairs_mut()
                    .append_pair("fields", FIELDS)
                    .append_pair("q", &format!("key:/works/{id}"));
                let found = self.get(url).await?.unwrap_or_default();
                let Some(mut candidate) = from_open_library(&found["docs"][0], &self.covers) else {
                    return Ok(None);
                };
                let work = self.open_library.join(&format!("works/{id}.json"))?;
                let work = self.get(work).await?.unwrap_or_default();
                // Either text, or an object with it.
                let description = &work["description"];
                let description = description.as_str().or(description["value"].as_str());
                candidate.details.description = description.and_then(plain_text);
                Ok(Some(Found {
                    candidate,
                    chapters: None,
                }))
            }
        }
    }

    pub async fn cover(&self, url: &str) -> Result<Vec<u8>> {
        let url: Url = url.parse()?;
        let ours = url.origin() == self.covers.origin();
        if !ours && !has_covers(&url) {
            bail!("the cover is somewhere unexpected");
        }
        let response = self.http.get(url).send().await?.error_for_status()?;
        body(response, LARGEST_COVER).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn answers_become_details() {
        let found = from_audnexus(&json!({
            "asin": "B002V5D7KC", "title": "Sourcery",
            "authors": [{"name": "Terry Pratchett"}],
            "narrators": [{"name": "A Reader"}],
            "summary": "<p>One.</p><p>Two.</p>",
            "seriesPrimary": {"name": "Discworld", "position": "Book 5"},
            "releaseDate": "2008-01-02T00:00:00Z",
            "genres": [{"name": "Fantasy", "type": "genre"}, {"name": "Funny", "type": "tag"}],
            "runtimeLengthMin": 10, "image": "https://example.org/a.jpg",
        }))
        .unwrap();
        assert_eq!(found.details.series[0].number.as_deref(), Some("5"));
        assert_eq!(found.details.genres, ["Fantasy"]);
        assert_eq!(found.details.description.as_deref(), Some("One.\n\nTwo."));
        assert_eq!(found.duration, Some(600.0));

        let covers = "https://covers.openlibrary.org/".parse().unwrap();
        let found = from_open_library(
            &json!({
                "key": "/works/OL1W", "title": "Emma", "author_name": ["Jane Austen"],
                "first_publish_year": 1815, "cover_i": 12, "language": ["eng", "fre"],
            }),
            &covers,
        )
        .unwrap();
        assert_eq!(found.id, "OL1W");
        assert_eq!(
            found.cover.as_deref(),
            Some("https://covers.openlibrary.org/b/id/12-L.jpg")
        );
        assert_eq!(found.details.language, None);
    }

    #[tokio::test]
    async fn covers_only_come_from_where_they_should() {
        let lookup = Lookup::new("us").unwrap();
        for url in [
            "http://m.media-amazon.com/a.jpg",
            "https://localhost/a.jpg",
            "https://169.254.169.254/latest",
            "https://media-amazon.com.example.org/a.jpg",
            "https://notarchive.org/a.jpg",
            "file:///etc/passwd",
        ] {
            let problem = lookup.cover(url).await.unwrap_err().to_string();
            assert!(problem.contains("unexpected"), "{url}: {problem}");
        }
        assert!(has_covers(
            &"https://ia800.us.archive.org/x".parse().unwrap()
        ));
    }

    #[test]
    fn series_positions_are_cleaned() {
        assert_eq!(number("2, Dramatized Adaptation").as_deref(), Some("2"));
        assert_eq!(number("Book 1.5").as_deref(), Some("1.5"));
        assert_eq!(number("none"), None);
    }
}
