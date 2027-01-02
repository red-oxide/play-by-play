// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Requests, one after another, by an admin, somebody else and a stranger. Nothing may
//! fail with a 500, change what one may not, or make the feed of changes go back.
#![no_main]

use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, LazyLock},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use http_body_util::BodyExt;
use libfuzzer_sys::fuzz_target;
use pbpd::{api, app::App, config::Config, db::Db};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tower::ServiceExt;
use zip::write::SimpleFileOptions;

/// Those left out wait for something else: another server, a scan, or a change.
const LEFT_OUT: [&str; 5] = ["/matches", "/match", "/events", "/uploads", "/scan"];

struct Route {
    method: String,
    path: String,
    for_admins: bool,
}

struct World {
    runtime: Runtime,
    app: Arc<App>,
    router: Router,
    /// The database each sequence starts with.
    database: PathBuf,
    copy: PathBuf,
    /// An admin's, somebody else's, and nobody's.
    tokens: [String; 3],
    books: Vec<String>,
    routes: Vec<Route>,
    _folder: tempfile::TempDir,
}

fn wav(seconds: u32) -> Vec<u8> {
    let size = seconds * 1000;
    let mut file = b"RIFF".to_vec();
    file.extend((36 + size).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\xe8\x03\0\0\xe8\x03\0\0\x01\0\x08\0data");
    file.extend(size.to_le_bytes());
    file.resize(file.len() + size as usize, 0x80);
    file
}

fn epub(title: &str) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let text = "word ".repeat(200);
    let opf = format!(
        r#"<package xmlns:dc="d"><metadata><dc:title>{title}</dc:title></metadata><manifest>
        <item id="n" href="n.xhtml" properties="nav"/><item id="a" href="a.xhtml"/><item id="b" href="b.xhtml"/>
        </manifest><spine><itemref idref="a"/><itemref idref="b"/></spine></package>"#
    );
    for (name, text) in [
        (
            "META-INF/container.xml",
            r#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#,
        ),
        ("c.opf", &opf),
        (
            "n.xhtml",
            r#"<html><body><nav type="toc"><ol><li><a href="a.xhtml">One</a></li><li><a href="b.xhtml">Two</a></li></ol></nav></body></html>"#,
        ),
        ("a.xhtml", &text),
        ("b.xhtml", &text),
    ] {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

static WORLD: LazyLock<World> = LazyLock::new(|| {
    // In memory, where there's such a place.
    let memory = std::path::Path::new("/dev/shm");
    let folder = if memory.is_dir() {
        tempfile::tempdir_in(memory).unwrap()
    } else {
        tempfile::tempdir().unwrap()
    };
    let root = folder.path();
    for name in ["Both", "Heard", "Read"] {
        let book = root.join("Books").join(name);
        fs::create_dir_all(&book).unwrap();
        if name != "Read" {
            fs::write(book.join("a.wav"), wav(60)).unwrap();
        }
        if name != "Heard" {
            fs::write(book.join("b.epub"), epub(name)).unwrap();
        }
    }
    let config = format!(
        "state_dir = '{0}/state'\n[libraries]\nbooks = '{0}/Books'\n[users]\nchris.admin = true\nanna = {{}}",
        root.display()
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = Arc::new(App::new(&Config::parse(&config).unwrap()).unwrap());
    let token = |user| api::add_device(&app, user, Some(user)).ok().unwrap().token;
    let tokens = [token("chris"), token("anna"), "0".repeat(64)];
    runtime.block_on(app.scan());
    let books: Vec<String> = app
        .db()
        .books()
        .unwrap()
        .into_iter()
        .map(|b| b.id)
        .collect();
    assert_eq!(books.len(), 3);
    let database = root.join("start.db");
    app.db().back_up(&database).unwrap();

    let spec = serde_json::to_value(api::spec()).unwrap();
    let mut routes = Vec::new();
    for (path, operations) in spec["paths"].as_object().unwrap() {
        if LEFT_OUT.iter().any(|end| path.contains(end)) {
            continue;
        }
        for (method, operation) in operations.as_object().unwrap() {
            let words = format!("{} {}", operation["summary"], operation["description"]);
            routes.push(Route {
                method: method.to_uppercase(),
                path: path.clone(),
                for_admins: words.contains("Admins only"),
            });
        }
    }
    World {
        router: api::router(&app),
        copy: root.join("copy.db"),
        runtime,
        app,
        database,
        tokens,
        books,
        routes,
        _folder: folder,
    }
});

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    fn byte(&mut self) -> u8 {
        let Some((first, rest)) = self.0.split_first() else {
            return 0;
        };
        self.0 = rest;
        *first
    }

    fn pick<T: Clone>(&mut self, of: &[T]) -> T {
        of[usize::from(self.byte()) % of.len()].clone()
    }

    /// Mostly numbers that make sense.
    fn number(&mut self) -> f64 {
        let byte = self.byte();
        match byte {
            250 => -1.0,
            251 => 1e300,
            252 => 1.0,
            253 => -0.0,
            254 => 59.999,
            255 => 5e-324,
            _ => f64::from(byte) / 4.0,
        }
    }

    fn text(&mut self) -> String {
        let length = usize::from(self.byte() % 32).min(self.0.len());
        let (text, rest) = self.0.split_at(length);
        self.0 = rest;
        String::from_utf8_lossy(text).into_owned()
    }

    fn maybe(&mut self, value: impl FnOnce(&mut Self) -> Value) -> Value {
        if self.byte() % 3 == 0 {
            Value::Null
        } else {
            value(self)
        }
    }

    fn time(&mut self) -> Value {
        self.maybe(|i| {
            json!(format!(
                "2026-{:02}-{:02}T0{}:00:00Z",
                i.byte() % 14,
                i.byte() % 33,
                i.byte() % 10
            ))
        })
    }

    fn id(&mut self) -> String {
        match self.byte() % 8 {
            7 => self.text(),
            n => format!("00000000-0000-4000-8000-00000000000{}", n % 3),
        }
    }

    fn book(&mut self) -> String {
        match self.byte() % 16 {
            15 => self.text(),
            n => WORLD.books[usize::from(n) % 3].clone(),
        }
    }

    fn place(&mut self) -> Value {
        json!({
            "href": self.maybe(|i| json!(i.pick(&["a.xhtml", "b.xhtml", "/a.xhtml#x", "%62.xhtml", "?"]))),
            "progression": self.maybe(|i| json!(i.number() / 62.0)),
            "total": self.maybe(|i| json!(i.number() / 62.0)),
            "locator": self.maybe(|i| json!({"x": i.text()})),
        })
    }

    /// Something like what a route takes, or anything.
    fn body(&mut self, route: &Route) -> Value {
        if self.byte() % 16 == 0 {
            let text = self.text();
            return serde_json::from_str(&text).unwrap_or(json!(text));
        }
        let path = route.path.as_str();
        let end = path
            .rsplit('/')
            .find(|p| !p.starts_with('{'))
            .unwrap_or_default();
        match end {
            "pair" => json!({"name": self.text()}),
            "pairings" => json!({"user": self.maybe(|i| json!(i.pick(&["chris", "anna", "x"])))}),
            "books" => {
                let mut edits = serde_json::Map::new();
                for _ in 0..self.byte() % 4 {
                    let key = self.pick(&[
                        "title",
                        "subtitle",
                        "authors",
                        "narrators",
                        "series",
                        "year",
                        "genres",
                        "isbn",
                        "nope",
                    ]);
                    let value = self.maybe(|i| match key {
                        "authors" | "narrators" | "genres" => json!([i.text()]),
                        "series" => {
                            json!([{"name": i.text(), "number": i.maybe(|i| json!(i.text()))}])
                        }
                        "year" => json!(i.byte()),
                        _ => json!(i.text()),
                    });
                    edits.insert(key.to_owned(), value);
                }
                Value::Object(edits)
            }
            "chapters" => {
                let count = self.byte() % 6;
                (0..count)
                    .map(|_| json!({"title": self.text(), "start": self.number()}))
                    .collect()
            }
            "merge" => json!({"other": self.book()}),
            "places" => json!({"audio": self.number(), "text": self.place()}),
            "progress" => json!({
                "at": self.time(),
                "audio": self.maybe(|i| json!(i.number())),
                "text": self.maybe(Self::place),
                "finished": self.maybe(|i| json!(i.byte() % 2 == 0)),
            }),
            "annotations" => json!({
                "book": self.book(),
                "kind": self.pick(&["bookmark", "highlight"]),
                "audio": self.maybe(|i| json!(i.number())),
                "text": self.maybe(Self::place),
                "end_audio": self.maybe(|i| json!(i.number())),
                "end_text": self.maybe(Self::place),
                "quote": self.maybe(|i| json!(i.text())),
                "changed": self.time(),
                "created": self.time(),
            }),
            "collections" => json!({
                "name": self.text(),
                "shared": self.byte() % 2 == 0,
                "books": [self.book(), self.book()],
                "changed": self.time(),
            }),
            "sessions" => json!({
                "book": self.book(),
                "format": self.pick(&["audio", "text"]),
                "started": self.time(),
                "ended": self.time(),
                "seconds": self.number(),
            }),
            _ => Value::Null,
        }
    }

    fn query(&mut self, route: &Route) -> String {
        let end = route.path.rsplit('/').next().unwrap_or_default();
        let raw: String = match self.byte() % 4 {
            0 => return String::new(),
            _ => match end {
                "place" => format!("audio={}", self.number()),
                "changes" => format!("since={}", self.byte()),
                "stats" => format!(
                    "from=2026-0{}-01&tz={}",
                    self.byte() % 10,
                    self.pick(&["UTC", "America/New_York", "../etc"])
                ),
                "books" => format!(
                    "q={}&sort={}&status={}&author={}",
                    self.text(),
                    self.pick(&["title", "author", "x"]),
                    self.pick(&["unread", "finished"]),
                    self.text()
                ),
                "cover" => format!("width={}", self.byte()),
                _ => self.text(),
            },
        };
        let plain = |b: u8| b.is_ascii_alphanumeric() || b"=&-_.".contains(&b);
        raw.bytes().fold("?".to_owned(), |all, b| {
            if plain(b) {
                all + &char::from(b).to_string()
            } else {
                all + &format!("%{b:02X}")
            }
        })
    }
}

fuzz_target!(|data: &[u8]| {
    let world = &*WORLD;
    // The one before has to be closed first.
    *world.app.db() = Db::in_memory().unwrap();
    let _ = fs::remove_file(world.copy.with_extension("db-wal"));
    let _ = fs::remove_file(world.copy.with_extension("db-shm"));
    fs::copy(&world.database, &world.copy).unwrap();
    *world.app.db() = Db::open(&world.copy).unwrap();
    for code in world.app.pairings.waiting(0) {
        world.app.pairings.refuse(&code.code, 0);
    }
    let mut input = Input(data);
    let mut seq = world.app.db().seq().unwrap();
    for _ in 0..24 {
        if input.0.is_empty() {
            break;
        }
        let route = &world.routes[usize::from(input.byte()) % world.routes.len()];
        let who = usize::from(input.byte() % 8).saturating_sub(5);
        let id = if route.path.contains("/books/") {
            input.book()
        } else {
            input.id()
        };
        let id: String = id
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'-' {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect();
        // Another route's, or nobody's.
        let id = if id.is_empty() { "-".to_owned() } else { id };
        let path = route
            .path
            .replace("{id}", &id)
            .replace("{index}", "0")
            .replace("{code}", "ABC-DEF")
            .replace("{poll_id}", "x");
        let path = path + &input.query(route);
        let mut request = Request::builder()
            .method(route.method.as_str())
            .uri(&path)
            .header(header::CONTENT_TYPE, "application/json");
        request = request.header(
            header::AUTHORIZATION,
            format!("Bearer {}", world.tokens[who]),
        );
        // Takes away the device that asks, which is fine, but ends the rest.
        if route.path.contains("/devices/") {
            continue;
        }
        let body = input.body(route);
        let request = request.body(Body::from(body.to_string())).unwrap();
        let (status, answer) = world.runtime.block_on(async {
            let response = world.router.clone().oneshot(request).await.unwrap();
            let status = response.status();
            (
                status,
                response.into_body().collect().await.unwrap().to_bytes(),
            )
        });
        let say = || {
            format!(
                "{} {path} by {who} with {body}: {status} {}",
                route.method,
                String::from_utf8_lossy(&answer)
            )
        };
        assert!(!status.is_server_error(), "{}", say());
        let public = !route.path.starts_with("/api/v1/")
            || route.path.contains("/pair") && !route.path.contains("/pairings")
            || route.path.contains("openapi");
        if who == 2 && !public {
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{}", say());
        }
        if who == 1 && route.for_admins {
            assert!(status.is_client_error(), "{}", say());
        }
        let now = world.app.db().seq().unwrap();
        assert!(now >= seq, "{}", say());
        assert!(
            now == seq || status.is_success(),
            "a refused request changed something: {}",
            say()
        );
        seq = now;
    }
    // Everything can still be read, and is where it can be.
    let db = world.app.db();
    for user in ["chris", "anna"] {
        db.changes(user, 0).unwrap();
        db.annotations(user, None).unwrap();
        db.collections(user).unwrap();
        for progress in db.all_progress(user).unwrap() {
            assert!((0.0..=1.0).contains(&progress.fraction), "{progress:?}");
            assert!(
                progress.audio.is_none_or(|a| (0.0..=60.0).contains(&a)),
                "{progress:?}"
            );
            let total = progress.text.and_then(|t| t.total);
            assert!(total.is_none_or(|t| (0.0..=1.0).contains(&t)));
        }
    }
});
