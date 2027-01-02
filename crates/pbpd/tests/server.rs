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
    import::{Import, ImportBook, ImportBookmark, ImportCollection, ImportProgress, ImportSession},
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
            "state_dir = '{0}/state'\nuploads = 'books'\n[libraries]\nbooks = '{0}/Books'\n[users]\nchris.admin = true\nanna = {{}}",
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

const ID: &str = "7D0C5E1A-2B7B-4E0B-8C39-0D5C3E0F9A01";

#[tokio::test]
async fn annotations_collections_and_time_are_kept() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    let start = server.get("/changes").await["next"].clone();

    let mark = json!({"book": id, "audio": 30.0, "note": "Here"});
    let made = server
        .ok("PUT", &format!("/annotations/{ID}"), mark.clone())
        .await;
    assert!(made["annotation"]["text"]["href"].is_string());
    let list = json!({"name": "Gothic", "books": [id], "shared": true});
    server
        .ok("PUT", &format!("/collections/{ID}"), list.clone())
        .await;
    let changes = server.get(&format!("/changes?since={start}")).await;
    // One id, however it was written.
    assert_eq!(changes["annotations"][0]["id"], json!(ID.to_lowercase()));
    assert_eq!(changes["collections"][0]["owner"], "chris");
    let (_, hers) = server
        .ask(
            &server.anna,
            "GET",
            &format!("/changes?since={start}"),
            Value::Null,
        )
        .await;
    assert_eq!(
        (&hers["annotations"], &hers["collections"][0]["name"]),
        (&json!([]), &json!("Gothic"))
    );
    let (_, shared) = server
        .ask(
            &server.anna,
            "GET",
            &format!("/collections/{}", ID.to_lowercase()),
            Value::Null,
        )
        .await;
    assert_eq!(shared["books"][0]["title"], "Dracula");
    let (status, _) = server
        .ask(&server.anna, "PUT", &format!("/collections/{ID}"), list)
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    server
        .ok("DELETE", &format!("/annotations/{ID}"), Value::Null)
        .await;
    assert_eq!(
        server.get(&format!("/books/{id}/annotations")).await,
        json!([])
    );
    let stale = json!({"book": id, "audio": 30.0, "changed": "2020-01-01T00:00:00Z"});
    let (status, _) = server
        .ask(&server.chris, "PUT", &format!("/annotations/{ID}"), stale)
        .await;
    assert_eq!(status, StatusCode::GONE);
    let (status, _) = server
        .ask(&server.chris, "PUT", "/annotations/nope", mark)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    let session = json!({
        "book": id, "format": "audio", "seconds": 90.0,
        "started": "2026-07-01T03:00:00Z", "ended": "2026-07-01T03:02:00Z",
    });
    server.ok("PUT", &format!("/sessions/{ID}"), session).await;
    let stats = server
        .get("/stats?tz=America/New_York&from=2026-06-30&to=2026-06-30")
        .await;
    assert_eq!(
        (&stats["listening"], &stats["days"][0]["date"]),
        (&json!(90.0), &json!("2026-06-30"))
    );
    assert_eq!(server.get("/sessions").await[0]["device"], "chris phone");
    let (status, _) = server
        .ask(&server.chris, "GET", "/stats?tz=Mars", Value::Null)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

impl Server {
    async fn put_file(
        &self,
        upload: &str,
        index: usize,
        offset: usize,
        bytes: &[u8],
    ) -> (StatusCode, Value) {
        let request = Request::put(format!(
            "/api/v1/uploads/{upload}/files/{index}?offset={offset}"
        ))
        .header(header::AUTHORIZATION, format!("Bearer {}", self.chris))
        .body(Body::from(bytes.to_vec()))
        .unwrap();
        let response = self.send(request).await;
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap_or_default())
    }

    /// Sends one file whole, and returns what came of finishing it.
    async fn upload(&self, name: &str, bytes: &[u8], mut more: Value) -> (StatusCode, Value) {
        more["files"] = json!([{"name": name, "size": bytes.len()}]);
        let upload = self.ok("POST", "/uploads", more).await;
        let id = upload["id"].as_str().unwrap();
        assert_eq!(self.put_file(id, 0, 0, bytes).await.0, StatusCode::OK);
        self.ask(
            &self.chris,
            "POST",
            &format!("/uploads/{id}/finish"),
            Value::Null,
        )
        .await
    }
}

#[tokio::test]
async fn books_are_uploaded_in_parts() {
    let server = Server::new().await;
    let books = server.folder.path().join("Books");
    let away = tempfile::tempdir().unwrap();
    wav(&away.path().join("a.wav"), 20);
    let sound = fs::read(away.path().join("a.wav")).unwrap();

    let request = json!({
        "files": [{"name": "2.wav", "size": sound.len()}, {"name": "1.wav", "size": sound.len()}],
        "details": {"title": "Persuasion: A Novel", "authors": ["Jane Austen"]},
    });
    assert_eq!(
        server
            .ask(&server.anna, "POST", "/uploads", request.clone())
            .await
            .0,
        StatusCode::FORBIDDEN
    );
    let upload = server.ok("POST", "/uploads", request).await;
    let id = upload["id"].as_str().unwrap();
    // Cut off, gone on with from the wrong place, and then from the right one.
    let (_, state) = server.put_file(id, 0, 0, &sound[..1000]).await;
    assert_eq!(state["files"][0]["received"], 1000);
    assert_eq!(
        server.put_file(id, 0, 2000, &sound[2000..]).await.0,
        StatusCode::CONFLICT
    );
    let finish = format!("/uploads/{id}/finish");
    assert_eq!(
        server
            .ask(&server.chris, "POST", &finish, Value::Null)
            .await
            .0,
        StatusCode::CONFLICT
    );
    assert_eq!(
        server.put_file(id, 0, 1000, &sound[1000..]).await.0,
        StatusCode::OK
    );
    let mut long = sound.clone();
    long.push(0);
    assert_eq!(
        server.put_file(id, 1, 0, &long).await.0,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    assert_eq!(server.put_file(id, 1, 0, &sound).await.0, StatusCode::OK);

    // A scan in the meantime doesn't see it.
    server.app.scan().await;
    assert_eq!(server.get("/books").await.as_array().unwrap().len(), 2);
    let book = server.ok("POST", &finish, Value::Null).await;
    assert_eq!(book["details"]["authors"], json!(["Jane Austen"]));
    assert_eq!(book["audio"]["files"][0]["name"], "1.wav");
    assert!(books.join("Persuasion - A Novel/2.wav").exists());
    assert!(!books.join(".play-by-play").exists());
    assert_eq!(
        server
            .ask(&server.chris, "POST", &finish, Value::Null)
            .await
            .0,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn an_upload_joins_its_other_format() {
    let server = Server::new().await;
    let books = server.folder.path().join("Books");
    let away = tempfile::tempdir().unwrap();
    wav(&away.path().join("a.wav"), 20);
    epub(&away.path().join("a.epub"), "Dracula", "Bram Stoker", &[10]);
    epub(
        &away.path().join("b.epub"),
        "Some Title",
        "Jane Austen",
        &[10],
    );
    let sound = fs::read(away.path().join("a.wav")).unwrap();
    let text = fs::read(away.path().join("a.epub")).unwrap();
    let other = fs::read(away.path().join("b.epub")).unwrap();

    // By name, though Emma is a file with others in its folder.
    let emma = server.id("emma").await;
    let (status, book) = server.upload("x.wav", &sound, json!({"book": emma})).await;
    assert_eq!(status, StatusCode::OK, "{book}");
    assert_eq!(book["id"], json!(emma));
    assert!(books.join("Emma/Emma.wav").exists() && !book["text"].is_null());
    let (status, _) = server.upload("x.wav", &sound, json!({"book": emma})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Dracula has both, so this is another one. It doesn't go in with the first.
    let (_, book) = server.upload("x.epub", &text, json!({})).await;
    assert_ne!(book["id"], json!(null));
    assert!(books.join("Dracula/Dracula.epub").exists());
    let (_, again) = server.upload("x.epub", &text, json!({})).await;
    assert_ne!(book["id"], again["id"]);
    assert!(books.join("Dracula (Bram Stoker)/Dracula.epub").exists());

    // By title and author, into the folder that's there.
    let (_, heard) = server
        .upload(
            "Some Title.wav",
            &sound,
            json!({"details": {"authors": ["Jane Austen"]}}),
        )
        .await;
    let (_, both) = server.upload("b.epub", &other, json!({})).await;
    assert_eq!(heard["id"], both["id"]);
    assert!(books.join("Some Title/Some Title.epub").exists());
}

#[tokio::test]
async fn what_isnt_a_book_isnt_taken() {
    let server = Server::new().await;
    for files in [
        json!([]),
        json!([{"name": "a.exe", "size": 1}]),
        json!([{"name": "cover.jpg", "size": 1}]),
        json!([{"name": "a.epub", "size": 0}]),
        json!([{"name": "a.epub", "size": 1}, {"name": "A.epub", "size": 1}]),
    ] {
        let (status, _) = server
            .ask(&server.chris, "POST", "/uploads", json!({"files": files}))
            .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{files}");
    }
    let files = json!({"files": [{"name": "../../../a.epub", "size": 1}]});
    let upload = server.ok("POST", "/uploads", files).await;
    assert_eq!(upload["files"][0]["name"], "-..-..-a.epub");
    for id in ["..", "nope", "%2e%2e"] {
        let (status, _) = server
            .ask(
                &server.chris,
                "DELETE",
                &format!("/uploads/{id}"),
                Value::Null,
            )
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
    }

    let (status, answer) = server.upload("a.epub", b"not one", json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(answer["error"].as_str().unwrap().contains("can't be read"));
    assert_eq!(server.get("/books").await.as_array().unwrap().len(), 2);
    for upload in server.get("/uploads").await.as_array().unwrap() {
        let path = format!("/uploads/{}", upload["id"].as_str().unwrap());
        server.ok("DELETE", &path, Value::Null).await;
    }
    assert_eq!(server.get("/uploads").await, json!([]));

    // Not where the library should be mounted, either.
    let root = server.folder.path().join("Books");
    fs::rename(&root, server.folder.path().join("away")).unwrap();
    fs::create_dir(&root).unwrap();
    let files = json!({"files": [{"name": "a.epub", "size": 1}]});
    let (status, _) = server.ask(&server.chris, "POST", "/uploads", files).await;
    assert_eq!(status, StatusCode::CONFLICT);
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
                bookmarks: vec![ImportBookmark {
                    id: "0b2e9a53-6a1c-4b0e-9a55-1f2f0c9f3d11".into(),
                    user: "anna".into(),
                    audio: 12.0,
                    note: "Here".into(),
                    created: at("2026-01-02T00:00:00Z"),
                }],
                sessions: vec![ImportSession {
                    id: "0b2e9a53-6a1c-4b0e-9a55-1f2f0c9f3d12".into(),
                    user: "anna".into(),
                    started: at("2026-01-02T00:00:00Z"),
                    ended: at("2026-01-02T00:10:00Z"),
                    seconds: 500.0,
                }],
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
        collections: vec![ImportCollection {
            id: "0b2e9a53-6a1c-4b0e-9a55-1f2f0c9f3d13".into(),
            user: None,
            name: "Classics".into(),
            description: None,
            books: vec![1, 2, 0],
            changed: at("2026-01-02T00:00:00Z"),
        }],
        shared_owner: "chris".into(),
        dry_run: false,
    };
    // Again changes nothing.
    for taken in [1, 0] {
        let request = Request::post("/control/import")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_string(&import).unwrap()))
            .unwrap();
        let routes = control::router(&server.app, server.folder.path().join("backups"));
        let response = routes.oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let report: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(report["problems"], json!([]));
        assert_eq!(report["collections"], taken);
        assert_eq!(report["books"][0]["bookmarks"], taken);
        assert_eq!(report["books"][0]["sessions"], taken);
    }
    let (_, marks) = server
        .ask(&server.anna, "GET", "/annotations", Value::Null)
        .await;
    assert_eq!(
        (&marks[0]["audio"], &marks[0]["note"]),
        (&json!(12.0), &json!("Here"))
    );
    let (_, lists) = server
        .ask(&server.anna, "GET", "/collections", Value::Null)
        .await;
    assert_eq!(lists[0]["books"], json!([emma, dracula]));
    let (_, stats) = server.ask(&server.anna, "GET", "/stats", Value::Null).await;
    assert_eq!(stats["listening"], 500.0);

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

/// What one person, or a stranger, can't do to everyone else.
#[tokio::test]
async fn nobody_can_send_more_than_makes_sense() {
    let server = Server::new().await;
    let id = server.id("emma").await;
    let anna = &server.anna;
    let big = "x".repeat(20_000);
    let progress = format!("/books/{id}/progress");
    let place = json!({"text": {"total": 0.5, "locator": {"x": big}}});
    let (status, _) = server.ask(anna, "PUT", &progress, place).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let mark = json!({"book": id, "kind": "bookmark", "text": {"total": 0.5, "locator": big}});
    let address = format!("/annotations/{}", uuid::Uuid::new_v4());
    let (status, _) = server.ask(anna, "PUT", &address, mark).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let list = json!({"name": "a", "books": vec![&id; 6000]});
    let address = format!("/collections/{}", uuid::Uuid::new_v4());
    let (status, _) = server.ask(anna, "PUT", &address, list).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // And nothing is read that's larger than any of these should be.
    let huge = json!({"text": {"total": 0.5, "locator": "x".repeat(2 << 20)}});
    let (status, _) = server.ask(anna, "PUT", &progress, huge).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let title = json!({"title": "x".repeat(5000)});
    let (status, _) = server
        .ask(&server.chris, "PATCH", &format!("/books/{id}"), title)
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn places_matched_by_hand_dont_pile_up() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    for second in 0..120 {
        let place =
            json!({"audio": f64::from(second), "text": {"total": f64::from(second) / 400.0}});
        let (status, _) = server
            .ask(&server.anna, "POST", &format!("/books/{id}/places"), place)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let database = server.folder.path().join("state/play-by-play.db");
    let database = rusqlite::Connection::open(database).unwrap();
    let kept: i64 = database
        .query_row("SELECT count(*) FROM places", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, 100);
}

#[tokio::test]
async fn a_link_put_where_a_book_was_isnt_followed() {
    let server = Server::new().await;
    let (emma, dracula) = (server.id("emma").await, server.id("dracula").await);
    let outside = server.folder.path().join("state/play-by-play.db");
    let book = server.folder.path().join("Books/new/emma.epub");
    fs::remove_file(&book).unwrap();
    std::os::unix::fs::symlink(&outside, &book).unwrap();
    let (status, _) = server
        .ask(
            &server.anna,
            "GET",
            &format!("/books/{emma}/text"),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Nor one a folder further up.
    let stoker = server.folder.path().join("Books/Bram Stoker");
    let elsewhere = server.folder.path().join("elsewhere");
    fs::rename(&stoker, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &stoker).unwrap();
    for part in ["audio/0", "cover"] {
        let address = format!("/books/{dracula}/{part}");
        let (status, _) = server.ask(&server.anna, "GET", &address, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{part}");
    }
}

#[tokio::test]
async fn answers_cant_be_used_as_pages() {
    let server = Server::new().await;
    let id = server.id("emma").await;
    for (path, kept) in [
        ("/health".to_owned(), "no-store"),
        ("/nowhere".to_owned(), "no-store"),
        ("/api/v1/books".to_owned(), "no-store"),
        (format!("/api/v1/books/{id}/text"), "private, no-cache"),
    ] {
        let request = Request::get(&path)
            .header(header::AUTHORIZATION, format!("Bearer {}", server.anna))
            .body(Body::empty());
        let response = server.send(request.unwrap()).await;
        let header = |name| response.headers()[name].to_str().unwrap().to_owned();
        assert_eq!(header(header::X_CONTENT_TYPE_OPTIONS), "nosniff", "{path}");
        assert!(
            header(header::CONTENT_SECURITY_POLICY).contains("sandbox"),
            "{path}"
        );
        assert_eq!(header(header::CACHE_CONTROL), kept, "{path}");
    }
}

/// Every route, as nobody, as someone who isn't an admin, and with nonsense.
#[tokio::test]
async fn every_route_checks_who_asks() {
    let server = Server::new().await;
    let spec = serde_json::to_value(api::spec()).unwrap();
    let id = server.id("emma").await;
    let mut admins = 0;
    for (path, operations) in spec["paths"].as_object().unwrap() {
        let public = path == "/health"
            || path.contains("/pair") && !path.contains("/pairings")
            || path.contains("openapi");
        let Some(path) = path
            .strip_prefix("/api/v1")
            .filter(|p| !public && *p != "/events")
        else {
            continue;
        };
        let real = path
            .replace("{id}", &id)
            .replace("{index}", "0")
            .replace("{code}", "ABC-DEF");
        for (method, operation) in operations.as_object().unwrap() {
            let method = method.to_uppercase();
            for token in ["", "nonsense", &"0".repeat(64)] {
                let (status, _) = server.ask(token, &method, &real, json!({})).await;
                assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
            }
            let words = format!("{} {}", operation["summary"], operation["description"]);
            if words.contains("Admins only") {
                admins += 1;
                let body = match real.rsplit('/').next().unwrap() {
                    "chapters" => json!([]),
                    "merge" => json!({"other": id}),
                    "match" => json!({"source": "audible", "id": "B000000000"}),
                    "uploads" => json!({"files": []}),
                    _ => json!({}),
                };
                let (status, answer) = server.ask(&server.anna, &method, &real, body).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{method} {path}: {answer}");
            }
        }
    }
    assert!(admins >= 20, "only {admins} routes are for admins");
}

/// An M4B that says a second has no parts, which the crate that reads them divides by.
/// The fuzzer found it: one such file used to end every scan of its library.
#[tokio::test]
async fn a_damaged_file_doesnt_stand_in_for_the_rest() {
    fn atom(name: &[u8], inside: &[u8]) -> Vec<u8> {
        let size = u32::try_from(inside.len() + 8).unwrap();
        [&size.to_be_bytes(), name, inside].concat()
    }
    let folder = tempfile::tempdir().unwrap();
    let books = folder.path().join("Books");
    epub(&books.join("Emma/Emma.epub"), "Emma", "Jane Austen", &[10]);
    let mut header = [0; 100];
    // The time scale at 12 stays 0.
    header[16..20].copy_from_slice(&1000_u32.to_be_bytes());
    let file = [
        atom(b"ftyp", b"M4B \0\0\0\0isom"),
        atom(b"moov", &atom(b"mvhd", &header)),
    ];
    fs::create_dir_all(books.join("Dracula")).unwrap();
    fs::write(books.join("Dracula/a.m4b"), file.concat()).unwrap();
    let server = Server::start(folder).await;
    assert_eq!(server.get("/books").await.as_array().unwrap().len(), 1);
    let problems = server.get("/status").await["problems"].to_string();
    assert!(
        problems.contains("a.m4b") && problems.contains("damaged"),
        "{problems}"
    );
}

/// The red square in the sample files.
fn square() -> Vec<u8> {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files/book.m4b");
    pbpd::audio::cover(fs::File::open(sample).unwrap(), "m4b").unwrap()
}

#[tokio::test]
async fn covers_and_chapters_are_set_and_reset() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    let ask = async |method: &str, path: String, body: Vec<u8>| {
        let request = Request::builder()
            .method(method)
            .uri(format!("/api/v1/books/{id}/{path}"))
            .header(header::AUTHORIZATION, format!("Bearer {}", server.chris));
        let response = server.send(request.body(Body::from(body)).unwrap()).await;
        let kind = response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .to_owned();
        (
            response.status(),
            kind,
            response.into_body().collect().await.unwrap().to_bytes(),
        )
    };
    assert_eq!(
        ask("GET", "cover".into(), vec![]).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(ask("PUT", "cover".into(), square()).await.0, StatusCode::OK);
    let (status, kind, bytes) = ask("GET", "cover".into(), vec![]).await;
    assert_eq!((status, kind.as_str()), (StatusCode::OK, "image/jpeg"));
    assert_eq!(bytes, square());
    assert_eq!(
        ask("GET", "cover?width=300".into(), vec![]).await.0,
        StatusCode::OK
    );
    let (status, ..) = ask("PUT", "cover".into(), b"not an image".to_vec()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, ..) = ask("PUT", "cover".into(), vec![0; 21 << 20]).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        ask("DELETE", "cover".into(), vec![]).await.0,
        StatusCode::OK
    );
    assert_eq!(
        ask("GET", "cover".into(), vec![]).await.0,
        StatusCode::NOT_FOUND
    );

    let chapters = format!("/books/{id}/chapters");
    let (status, _) = server
        .ask(
            &server.chris,
            "PUT",
            &chapters,
            json!([{"title": "x".repeat(2000), "start": 0}]),
        )
        .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let one = json!([{"title": "Only", "start": 0.0}]);
    let book = server.ok("PUT", &chapters, one).await;
    assert_eq!(book["audio"]["chapters"][0]["title"], "Only");
    let book = server.ok("DELETE", &chapters, Value::Null).await;
    assert_ne!(book["audio"]["chapters"][0]["title"], "Only");
}

#[tokio::test]
async fn books_are_taken_apart_and_places_found() {
    let server = Server::new().await;
    let id = server.id("dracula").await;
    let found = server.get(&format!("/books/{id}/place?total=0.5")).await;
    assert_eq!(found["audio"], 150.0);
    let found = server.get(&format!("/books/{id}/place?audio=150")).await;
    assert_eq!(found["text"]["total"], 0.5);
    let places = format!("/books/{id}/places");
    server
        .ok(
            "POST",
            &places,
            json!({"audio": 10.0, "text": {"total": 0.5}}),
        )
        .await;
    let found = server.get(&format!("/books/{id}/place?total=0.5")).await;
    assert_eq!(found["audio"], 10.0);
    server.ok("DELETE", &places, Value::Null).await;

    let text = server
        .ok("POST", &format!("/books/{id}/split"), Value::Null)
        .await;
    assert!(text["audio"].is_null());
    let other = json!({"other": text["id"]});
    let both = server
        .ok("POST", &format!("/books/{id}/merge"), other)
        .await;
    assert!(!both["text"].is_null());
    let (status, _) = server
        .ask(&server.chris, "GET", "/books/nothing", Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for (path, wrong) in [
        ("/books?sort=nope", 400),
        ("/stats?tz=Nowhere", 422),
        ("/stats?from=x", 400),
    ] {
        let (status, answer) = server.ask(&server.chris, "GET", path, Value::Null).await;
        assert_eq!(status.as_u16(), wrong, "{path}");
        assert!(answer["error"].is_string(), "{answer}");
    }
}

#[tokio::test]
async fn what_someone_made_can_be_deleted() {
    let server = Server::new().await;
    let id = server.id("emma").await;
    let new = || uuid::Uuid::new_v4().to_string();
    let (mark, list, session) = (new(), new(), new());
    let place = json!({"book": id, "kind": "bookmark", "text": {"total": 0.5}});
    server
        .ok("PUT", &format!("/annotations/{mark}"), place)
        .await;
    let books = json!({"name": "Mine", "books": [id]});
    server
        .ok("PUT", &format!("/collections/{list}"), books)
        .await;
    assert_eq!(
        server.get(&format!("/collections/{list}")).await["books"][0]["id"],
        json!(id)
    );
    let read = json!({
        "book": id, "format": "text", "seconds": 60,
        "started": "2026-12-01T10:00:00Z", "ended": "2026-12-01T10:01:00Z",
    });
    server
        .ok("PUT", &format!("/sessions/{session}"), read)
        .await;
    assert_eq!(server.get("/sessions").await.as_array().unwrap().len(), 1);
    for path in [
        format!("/annotations/{mark}"),
        format!("/collections/{list}"),
        format!("/sessions/{session}"),
    ] {
        let all = path.rsplit_once('/').unwrap().0;
        server.ok("DELETE", &path, Value::Null).await;
        assert_eq!(server.get(all).await, json!([]), "{all}");
    }
    server
        .ok("DELETE", &format!("/books/{id}/progress"), Value::Null)
        .await;
    let device = server.get("/devices").await;
    let device = device
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["user"] == "anna")
        .unwrap();
    // One's own or an admin's to take away.
    let others = server.get("/devices").await;
    let chris = others
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["user"] == "chris")
        .unwrap();
    let address = |d: &Value| format!("/devices/{}", d["id"]);
    let (status, _) = server
        .ask(&server.anna, "DELETE", &address(chris), Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    server.ok("DELETE", &address(device), Value::Null).await;
    let (status, _) = server.ask(&server.anna, "GET", "/me", Value::Null).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
