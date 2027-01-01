// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! The server as its clients see it, on a library of real files.

use std::{fs, io::Write, path::Path, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    http::{Request, Response, StatusCode, header},
    routing::get,
};
use http_body_util::BodyExt;
use pbpd::{
    api,
    app::App,
    config::Config,
    control,
    import::{Import, ImportBook, ImportProgress},
    lookup::Lookup,
    model::{Chapter, Details},
    organize,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use zip::write::SimpleFileOptions;

/// Silence: eight bits, a thousand samples a second.
fn wav(path: &Path, seconds: u32) {
    let size = seconds * 1000;
    let mut file = Vec::new();
    file.extend(b"RIFF");
    file.extend((36 + size).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    file.extend(1000_u32.to_le_bytes());
    file.extend(1000_u32.to_le_bytes());
    file.extend(b"\x01\0\x08\0data");
    file.extend(size.to_le_bytes());
    file.resize(file.len() + size as usize, 0x80);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, file).unwrap();
}

/// A book with chapters of this many letters.
fn epub(path: &Path, title: &str, author: &str, chapters: &[usize]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
    let mut add = |name: &str, text: &str| {
        zip.start_file(name, SimpleFileOptions::default()).unwrap();
        zip.write_all(text.as_bytes()).unwrap();
    };
    add(
        "META-INF/container.xml",
        r#"<container><rootfiles><rootfile full-path="c.opf"/></rootfiles></container>"#,
    );
    let (mut items, mut spine, mut links) = (String::new(), String::new(), String::new());
    for (i, letters) in chapters.iter().enumerate() {
        items += &format!(r#"<item id="c{i}" href="c{i}.xhtml"/>"#);
        spine += &format!(r#"<itemref idref="c{i}"/>"#);
        links += &format!(r#"<li><a href="c{i}.xhtml">Chapter {}</a></li>"#, i + 1);
        add(
            &format!("c{i}.xhtml"),
            &format!("<html><body><p>{}</p></body></html>", "a".repeat(*letters)),
        );
    }
    add(
        "n.xhtml",
        &format!(
            r#"<html xmlns:epub="e"><body><nav epub:type="toc"><ol>{links}</ol></nav></body></html>"#
        ),
    );
    add(
        "c.opf",
        &format!(
            r#"<package xmlns:dc="d"><metadata><dc:title>{title}</dc:title><dc:creator>{author}</dc:creator></metadata>
        <manifest><item id="n" href="n.xhtml" properties="nav"/>{items}</manifest><spine>{spine}</spine></package>"#
        ),
    );
    zip.finish().unwrap();
}

struct Server {
    folder: tempfile::TempDir,
    app: Arc<App>,
    chris: String,
    anna: String,
}

impl Server {
    /// A library with Dracula in two places and Emma only as an ebook.
    async fn new() -> Server {
        let folder = tempfile::tempdir().unwrap();
        let books = folder.path().join("Books");
        wav(&books.join("Bram Stoker/Dracula/part 1.wav"), 100);
        wav(&books.join("Bram Stoker/Dracula/part 2.wav"), 200);
        epub(
            &books.join("new/drac.epub"),
            "Dracula",
            "Stoker, Bram",
            &[1000, 3000],
        );
        epub(
            &books.join("new/emma.epub"),
            "Emma",
            "Jane Austen",
            &[500, 500],
        );
        Self::start(folder).await
    }

    async fn start(folder: tempfile::TempDir) -> Server {
        let config = format!(
            "state_dir = '{0}/state'\n[libraries]\nbooks = '{0}/Books'\n[users]\nchris.admin = true\nanna = {{}}",
            folder.path().display()
        );
        let app = App::new(&Config::parse(&config).unwrap()).unwrap();
        Self::with(folder, app).await
    }

    async fn with(folder: tempfile::TempDir, app: App) -> Server {
        let app = Arc::new(app);
        let token = |user| {
            api::add_device(&app, &format!("{user} phone"), Some(user))
                .ok()
                .unwrap()
                .token
        };
        let (chris, anna) = (token("chris"), token("anna"));
        app.scan().await;
        Server {
            folder,
            app,
            chris,
            anna,
        }
    }

    async fn send(&self, request: Request<Body>) -> Response<Body> {
        api::router(&self.app).oneshot(request).await.unwrap()
    }

    async fn ask(&self, token: &str, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {token}"))
            .header(header::CONTENT_TYPE, "application/json");
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let response = self.send(request.body(body).unwrap()).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.ask(&self.chris, method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    async fn get(&self, path: &str) -> Value {
        self.ok("GET", path, Value::Null).await
    }

    async fn id(&self, words: &str) -> String {
        let found = self.get(&format!("/books?q={words}")).await;
        assert_eq!(found.as_array().unwrap().len(), 1, "{words}: {found}");
        found[0]["id"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn a_reader_goes_from_audio_to_text_and_back() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    let book = server.get(&format!("/books/{id}")).await;
    assert_eq!(book["audio"]["duration"], 300.0);
    assert_eq!(book["matched_by"], "length");

    // With chapters that are in both, it's exact.
    let chapters =
        json!([{"title": "Chapter 1", "start": 0.0}, {"title": "Chapter 2", "start": 100.0}]);
    let book = server
        .ok("PUT", &format!("/books/{id}/chapters"), chapters)
        .await;
    assert_eq!(book["matched_by"], "chapters");

    let heard = server
        .ok(
            "PUT",
            &format!("/books/{id}/progress"),
            json!({"audio": 200.0}),
        )
        .await;
    assert_eq!(heard["progress"]["text"]["href"], "c1.xhtml");
    assert_eq!(heard["progress"]["text"]["progression"], 0.5);
    let read = json!({"text": {"href": "c0.xhtml", "progression": 0.5}});
    let read = server
        .ok("PUT", &format!("/books/{id}/progress"), read)
        .await;
    assert_eq!(read["progress"]["audio"], 50.0);
    let history = server.get(&format!("/books/{id}/history")).await;
    assert_eq!(history[0]["audio"], 200.0);

    // Nobody else sees it.
    let (_, hers) = server
        .ask(&server.anna, "GET", "/progress", Value::Null)
        .await;
    assert_eq!(hers, json!([]));
    assert_eq!(server.get("/progress").await.as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn books_are_grouped_and_filtered() {
    let server = Server::new().await;
    let (dracula, emma) = (server.id("dracula").await, server.id("emma").await);
    for (id, number) in [(&dracula, "10"), (&emma, "2")] {
        let series =
            json!({"series": [{"name": "Classics", "number": number}], "genres": ["Novel"]});
        server.ok("PATCH", &format!("/books/{id}"), series).await;
    }
    let done = json!({"text": {"total": 1.0}});
    server
        .ok("PUT", &format!("/books/{emma}/progress"), done)
        .await;

    let series = server.get("/series").await;
    assert_eq!(series[0]["books"][0]["book"]["id"], json!(emma));
    assert_eq!(series[0]["books"][0]["status"], "finished");
    assert_eq!(series[0]["next"], json!(dracula));
    // Progress is one's own.
    let (_, hers) = server
        .ask(&server.anna, "GET", "/series", Value::Null)
        .await;
    assert_eq!(
        (&hers[0]["finished"], &hers[0]["next"]),
        (&json!(0), &json!(emma))
    );

    let authors = server.get("/authors").await;
    assert_eq!(authors[0]["sort_name"], "Austen, Jane");
    assert_eq!(authors[1]["books"][0]["id"], json!(dracula));
    assert_eq!(server.get("/narrators").await, json!([]));
    assert_eq!(
        server.get("/genres").await,
        json!([{"name": "Novel", "books": 2}])
    );

    for (query, id) in [
        ("author=stoker,%20bram", &dracula),
        ("status=unread&genre=novel", &dracula),
        ("status=finished&series=classics", &emma),
    ] {
        let found = server.get(&format!("/books?{query}")).await;
        assert_eq!(found.as_array().unwrap().len(), 1, "{query}");
        assert_eq!(found[0]["id"], json!(id), "{query}");
    }
    assert_eq!(server.get("/books?sort=read").await[0]["id"], json!(emma));
    let (status, answer) = server
        .ask(&server.chris, "GET", "/books?sort=size", Value::Null)
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(answer["error"].is_string());
}

#[tokio::test]
async fn files_are_streamed_in_parts() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    let request = |path: &str| {
        Request::builder()
            .uri(format!("/api/v1/books/{id}/{path}"))
            .header(
                header::COOKIE,
                format!("play_by_play_token={}", server.chris),
            )
    };
    let part = request("audio/1")
        .header(header::RANGE, "bytes=0-3")
        .body(Body::empty())
        .unwrap();
    let part = server.send(part).await;
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.headers()[header::CONTENT_TYPE], "audio/wav");
    assert_eq!(part.into_body().collect().await.unwrap().to_bytes(), "RIFF");

    let text = server
        .send(request("text").body(Body::empty()).unwrap())
        .await;
    assert_eq!(text.headers()[header::CONTENT_TYPE], "application/epub+zip");
    let past = server
        .send(request("audio/2").body(Body::empty()).unwrap())
        .await;
    assert_eq!(past.status(), StatusCode::NOT_FOUND);
    let no_cover = server
        .send(request("cover").body(Body::empty()).unwrap())
        .await;
    assert_eq!(no_cover.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn devices_are_paired_by_an_admin() {
    let server = Server::new().await;
    let (status, _) = server.ask("wrong", "GET", "/books", Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let start = server.ok("POST", "/pair", json!({"name": "Tablet"})).await;
    let poll = format!("/pair/{}", start["poll_id"].as_str().unwrap());
    assert_eq!(
        server.ask("", "GET", &poll, Value::Null).await.0,
        StatusCode::ACCEPTED
    );

    let approve = format!("/pairings/{}", start["code"].as_str().unwrap());
    let body = json!({"user": "anna"});
    assert_eq!(
        server
            .ask(&server.anna, "POST", &approve, body.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    server.ok("POST", &approve, body).await;
    let (_, device) = server.ask("", "GET", &poll, Value::Null).await;
    let token = device["token"].as_str().unwrap();
    assert_eq!(
        server.ask(token, "GET", "/me", Value::Null).await.1["user"],
        "anna"
    );

    // She can revoke her own devices, and not his.
    let all = server.get("/devices").await;
    let of = |user: &str| {
        all.as_array()
            .unwrap()
            .iter()
            .find(|d| d["user"] == user)
            .unwrap()["id"]
            .to_string()
    };
    let (status, _) = server
        .ask(
            token,
            "DELETE",
            &format!("/devices/{}", of("chris")),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = server
        .ask(
            token,
            "DELETE",
            &format!("/devices/{}", of("anna")),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn only_admins_change_books() {
    let server = Server::new().await;
    let id = server.id("emma").await;
    for (method, path, body) in [
        ("PATCH", "", json!({"title": "x"})),
        ("PUT", "/chapters", json!([])),
        ("DELETE", "/cover", Value::Null),
        ("POST", "/merge", json!({"other": "x"})),
        ("POST", "/split", Value::Null),
        ("GET", "/matches", Value::Null),
        ("POST", "/match", json!({"source": "audible", "id": "x"})),
        ("DELETE", "/places", Value::Null),
    ] {
        let (status, _) = server
            .ask(&server.anna, method, &format!("/books/{id}{path}"), body)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    assert_eq!(
        server
            .ask(&server.anna, "GET", "/status", Value::Null)
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let (status, answer) = server
        .ask(
            &server.chris,
            "PATCH",
            &format!("/books/{id}"),
            json!({"titel": "x"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(answer["error"].as_str().unwrap().contains("titel"));
}

#[tokio::test]
async fn organizing_keeps_everyones_place() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    server
        .ok(
            "PUT",
            &format!("/books/{id}/progress"),
            json!({"audio": 120.0}),
        )
        .await;
    let root = server.folder.path().join("Books");

    let plan = organize::plan(
        &server.app.db().on_disk().unwrap(),
        &server.app.libraries,
        None,
    )
    .unwrap();
    let mut log = Vec::new();
    organize::apply(&plan.steps, std::slice::from_ref(&root), &mut log).unwrap();
    for file in [
        "Dracula/part 1.wav",
        "Dracula/Dracula.epub",
        "Dracula/metadata.json",
        "Emma/Emma.epub",
    ] {
        assert!(root.join(file).exists(), "{file}");
    }
    assert!(!root.join("Bram Stoker").exists() && !root.join("new").exists());

    for undone in [false, true] {
        if undone {
            organize::undo(
                std::str::from_utf8(&log).unwrap(),
                std::slice::from_ref(&root),
            )
            .unwrap();
            assert!(root.join("new/drac.epub").exists());
        }
        server.app.scan().await;
        let book = server.get(&format!("/books/{id}")).await;
        assert_eq!(book["progress"]["audio"], 120.0);
        assert_eq!(book["details"]["authors"], json!(["Bram Stoker"]));
        assert!(!book["text"].is_null());
        assert_eq!(server.get("/books").await.as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn a_library_that_isnt_mounted_loses_nothing() {
    let server = Server::new().await;
    let (root, away) = (
        server.folder.path().join("Books"),
        server.folder.path().join("away"),
    );
    fs::rename(&root, &away).unwrap();
    for empty in [false, true] {
        if empty {
            fs::create_dir(&root).unwrap();
        }
        server.app.scan().await;
        assert_eq!(server.get("/books").await.as_array().unwrap().len(), 2);
        assert_eq!(
            server.get("/status").await["problems"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }
    // One book that's gone is, and comes back.
    fs::remove_dir(&root).unwrap();
    fs::rename(&away, &root).unwrap();
    fs::rename(
        root.join("new/emma.epub"),
        server.folder.path().join("emma.epub"),
    )
    .unwrap();
    server.app.scan().await;
    assert_eq!(server.get("/books").await.as_array().unwrap().len(), 1);
    fs::rename(
        server.folder.path().join("emma.epub"),
        root.join("emma again.epub"),
    )
    .unwrap();
    server.app.scan().await;
    assert_eq!(server.get("/books").await.as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn books_come_over_from_audiobookshelf() {
    let server = Server::new().await;
    let (dracula, emma) = (server.id("dracula").await, server.id("emma").await);
    let at = |text: &str| text.parse().unwrap();
    let progress = |audio, text| ImportProgress {
        user: "anna".into(),
        audio,
        text,
        started: at("2026-01-01T00:00:00Z"),
        finished: None,
        at: at("2026-02-01T00:00:00Z"),
    };
    let books = server.folder.path().join("Books");
    let import = Import {
        books: vec![
            ImportBook {
                path: books.join("Bram Stoker/Dracula").display().to_string(),
                details: Details {
                    title: "Dracula".into(),
                    year: Some(1897),
                    ..Details::default()
                },
                chapters: vec![Chapter {
                    title: "Chapter 1".into(),
                    start: 0.0,
                }],
                progress: vec![progress(Some(30.0), None)],
            },
            // Somewhere else there, so it's found by its title and author.
            ImportBook {
                path: "/elsewhere/Emma".into(),
                details: Details {
                    title: "Emma".into(),
                    authors: vec!["Jane Austen".into()],
                    ..Details::default()
                },
                progress: vec![progress(None, Some(0.5))],
                ..ImportBook::default()
            },
            ImportBook {
                path: "/gone".into(),
                ..ImportBook::default()
            },
        ],
        dry_run: false,
    };
    let request = Request::post("/control/import").header(header::CONTENT_TYPE, "application/json");
    let request = request
        .body(Body::from(serde_json::to_string(&import).unwrap()))
        .unwrap();
    let routes = control::router(&server.app, server.folder.path().join("backups"));
    let response = routes.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let (_, book) = server
        .ask(
            &server.anna,
            "GET",
            &format!("/books/{dracula}"),
            Value::Null,
        )
        .await;
    assert_eq!(book["progress"]["audio"], 30.0);
    assert_eq!(book["progress"]["started"], "2026-01-01T00:00:00Z");
    assert_eq!(book["details"]["year"], 1897);
    assert_eq!(book["edited"], json!(["year"]));
    assert_eq!(book["audio"]["chapters"].as_array().unwrap().len(), 1);
    let (_, book) = server
        .ask(&server.anna, "GET", &format!("/books/{emma}"), Value::Null)
        .await;
    assert_eq!(book["progress"]["text"]["href"], "c1.xhtml");
}

/// Stands in for Audible, Audnexus and Open Library.
async fn bookshop(length: f64) -> url::Url {
    let book = json!({
        "asin": "B000000001", "title": "Dracula", "authors": [{"name": "Bram Stoker"}],
        "narrators": [{"name": "A Reader"}], "runtimeLengthMin": 5, "summary": "<p>Bites.</p>",
    });
    let chapters = json!({
        "runtimeLengthMs": length * 1000.0,
        "chapters": [{"title": "Chapter 1", "startOffsetMs": 0}, {"title": "Chapter 2", "startOffsetMs": 100_000}],
    });
    let emma = json!({"docs": [{"key": "/works/OL1W", "title": "Emma", "author_name": ["Jane Austen"], "first_publish_year": 1815}]});
    let routes = Router::new()
        .route(
            "/1.0/catalog/products",
            get(|| async {
                Json(json!({"products": [{"asin": "B000000001"}, {"asin": "B000000002"}]}))
            }),
        )
        .route("/books/B000000001", get(|| async { Json(book) }))
        .route(
            "/books/B000000001/chapters",
            get(|| async { Json(chapters) }),
        )
        .route("/search.json", get(|| async { Json(emma) }))
        .route(
            "/works/OL1W.json",
            get(|| async { Json(json!({"description": {"value": "Matches."}})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, routes).await });
    address.parse().unwrap()
}

#[tokio::test]
async fn details_are_taken_from_a_match() {
    for (length, same) in [(301.0, true), (400.0, false)] {
        let Server { folder, app, .. } = Server::new().await;
        let mut app = Arc::into_inner(app).unwrap();
        app.lookup = Lookup::at(&bookshop(length).await).unwrap();
        let server = Server::with(folder, app).await;

        let id = server.id("dracula").await;
        let found = server.get(&format!("/books/{id}/matches")).await;
        assert_eq!(found.as_array().unwrap().len(), 1);
        let body = json!({"source": "audible", "id": found[0]["id"], "chapters": true});
        let (status, answer) = server
            .ask(&server.chris, "POST", &format!("/books/{id}/match"), body)
            .await;
        let book = server.get(&format!("/books/{id}")).await;
        if same {
            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(book["matched_by"], "chapters");
            assert_eq!(book["details"]["description"], "Bites.");
        } else {
            // Another recording: nothing of it is taken.
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(book["edited"], json!([]));
        }

        let id = server.id("emma").await;
        let body = json!({"source": "open_library", "id": "OL1W"});
        let book = server.ok("POST", &format!("/books/{id}/match"), body).await;
        assert_eq!(book["details"]["year"], 1815);
        assert_eq!(book["details"]["description"], "Matches.");
    }
}

#[tokio::test]
async fn waiting_clients_hear_of_changes() {
    let server = Server::new().await;
    let id = server.id("emma").await;
    let request = Request::get("/api/v1/events")
        .header(header::AUTHORIZATION, format!("Bearer {}", server.chris));
    let mut events = server
        .send(request.body(Body::empty()).unwrap())
        .await
        .into_body();
    let mut next = async || {
        let frame = events.frame().await?.unwrap().into_data().unwrap();
        let text = String::from_utf8(frame.to_vec()).unwrap();
        text.trim().strip_prefix("data: ")?.parse::<i64>().ok()
    };
    let first = next().await.unwrap();
    server
        .ok(
            "PUT",
            &format!("/books/{id}/progress"),
            json!({"text": {"total": 0.5}}),
        )
        .await;
    let second = next().await.unwrap();
    assert!(second > first);
    let changes = server.get(&format!("/changes?since={first}")).await;
    assert_eq!(changes["progress"][0]["book"], json!(id));
    assert_eq!(changes["next"], second);
    // The stream ends, so stopping doesn't wait for it.
    server.app.stop();
    assert!(next().await.is_none());
}

#[test]
fn the_example_configuration_is_valid() {
    let example = include_str!("../../../contrib/play-by-play.toml");
    assert!(Config::parse(example).unwrap().users["chris"].admin);
}

#[tokio::test]
async fn old_backups_are_deleted() {
    let server = Server::new().await;
    let folder = server.folder.path().join("backups");
    for second in 0..4 {
        let now = jiff::Timestamp::from_second(1_800_000_000 + second).unwrap();
        control::back_up(&server.app, &folder, 2, now).unwrap();
    }
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
}
