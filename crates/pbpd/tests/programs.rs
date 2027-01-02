// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! `pbpd` and `pbp` as they're run, by someone at a terminal and by systemd.

use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::net::UnixDatagram,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::Duration,
};

use serde_json::{Value, json};

/// Silence, eight bits and a thousand samples a second, in a folder that says what it is.
fn wav(path: &Path, title: &str, seconds: u32) {
    let size = seconds * 1000;
    let mut file = Vec::from(*b"RIFF");
    file.extend((36 + size).to_le_bytes());
    file.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0");
    file.extend(1000_u32.to_le_bytes());
    file.extend(1000_u32.to_le_bytes());
    file.extend(b"\x01\0\x08\0data");
    file.extend(size.to_le_bytes());
    file.resize(file.len() + size as usize, 0x80);
    let folder = path.parent().unwrap();
    fs::create_dir_all(folder).unwrap();
    fs::write(path, file).unwrap();
    let details = json!({"title": title, "authors": ["Someone"]});
    fs::write(folder.join("metadata.json"), details.to_string()).unwrap();
}

/// A running server, told apart from others by its folder.
struct Running {
    folder: tempfile::TempDir,
    server: Child,
    address: SocketAddr,
    systemd: UnixDatagram,
}

impl Drop for Running {
    fn drop(&mut self) {
        // Killed, it couldn't say what it ran, for `just coverage`.
        if self.server.try_wait().is_ok_and(|ended| ended.is_none()) {
            self.stop();
            let _ = self.server.wait();
        }
    }
}

/// What the server says to systemd next, if it's within ten seconds.
fn next(systemd: &UnixDatagram) -> String {
    let mut buffer = [0; 512];
    let size = systemd.recv(&mut buffer).expect("it says something");
    String::from_utf8_lossy(&buffer[..size]).into_owned()
}

impl Running {
    fn new(library: impl FnOnce(&Path)) -> Running {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        fs::create_dir(root.join("Books")).unwrap();
        library(&root.join("Books"));
        let config = format!(
            "listen = '127.0.0.1:0'\nstate_dir = '{0}/state'\n[libraries]\nbooks = '{0}/Books'\n\
             [users]\nchris.admin = true\nanna = {{}}",
            root.display()
        );
        fs::write(root.join("config.toml"), config).unwrap();
        let systemd = UnixDatagram::bind(root.join("notify")).unwrap();
        systemd
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let server = Command::new(env!("CARGO_BIN_EXE_pbpd"))
            .arg("--config")
            .arg(root.join("config.toml"))
            .env("NOTIFY_SOCKET", root.join("notify"))
            .env("WATCHDOG_USEC", "1000000")
            .env_remove("WATCHDOG_PID")
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let ready = next(&systemd);
        let address = ready.strip_prefix("READY=1\nSTATUS=listening on ");
        let address = address.expect(&ready).trim().parse().unwrap();
        let running = Running {
            folder,
            server,
            address,
            systemd,
        };
        running.hears(" books");
        running
    }

    /// Waits until systemd hears this.
    fn hears(&self, words: &str) -> String {
        loop {
            let said = next(&self.systemd);
            if said.contains(words) {
                return said;
            }
        }
    }

    fn stop(&self) {
        let id = i32::try_from(self.server.id()).unwrap();
        let id = rustix::process::Pid::from_raw(id).unwrap();
        // Fails when it's over already.
        let _ = rustix::process::kill_process(id, rustix::process::Signal::TERM);
    }

    fn path(&self, path: &str) -> PathBuf {
        self.folder.path().join(path)
    }

    fn pbp(&self, words: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_pbp"))
            .env("PBP_CONTROL_SOCKET", self.path("state/control.sock"))
            .args(words)
            .output()
            .unwrap()
    }

    fn ok(&self, words: &[&str]) -> String {
        let output = self.pbp(words);
        let said = String::from_utf8(output.stdout).unwrap();
        let problem = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{words:?}: {said}{problem}");
        said
    }

    fn fails(&self, words: &[&str]) -> String {
        let output = self.pbp(words);
        assert!(!output.status.success(), "{words:?}");
        String::from_utf8(output.stderr).unwrap()
    }

    /// Asks over the network, without a library for it.
    fn ask(&self, method: &str, path: &str, token: &str, body: &Value) -> (u16, Value) {
        let body = body.to_string();
        let mut stream = TcpStream::connect(self.address).unwrap();
        write!(
            stream,
            "{method} /api/v1{path} HTTP/1.1\r\nHost: a\r\nConnection: close\r\n\
             Authorization: Bearer {token}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").unwrap();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, serde_json::from_str(body).unwrap_or_default())
    }
}

#[test]
fn devices_are_let_in_and_out() {
    let running = Running::new(|_| {});
    assert!(running.ok(&["pairings"]).contains("No devices"));
    let (status, asked) = running.ask("POST", "/pair", "", &json!({"name": "Phone"}));
    assert_eq!(status, 200);
    let code = asked["code"].as_str().unwrap();
    assert_eq!(running.ok(&["pairings"]).trim(), format!("{code}  Phone"));
    assert!(running.fails(&["approve", code]).contains("which user"));
    running.ok(&["approve", &code.to_lowercase(), "--user", "anna"]);
    let poll = format!("/pair/{}", asked["poll_id"].as_str().unwrap());
    let (_, device) = running.ask("GET", &poll, "", &Value::Null);
    let token = device["token"].as_str().unwrap();
    assert_eq!(
        running.ask("GET", "/me", token, &Value::Null).1["user"],
        "anna"
    );

    let (_, other) = running.ask("POST", "/pair", "", &json!({"name": "Other"}));
    running.ok(&["refuse", other["code"].as_str().unwrap()]);
    assert!(running.ok(&["pairings"]).contains("No devices"));

    let made = running.ok(&["add-device", "script", "--user", "chris"]);
    assert_eq!(
        running.ask("GET", "/status", made.trim(), &Value::Null).0,
        200
    );
    let devices = running.ok(&["devices"]);
    assert!(devices.contains("anna's Phone") && devices.contains("chris's script"));
    let phone = devices.lines().find(|l| l.contains("Phone")).unwrap();
    running.ok(&["revoke", phone.split_whitespace().next().unwrap()]);
    assert_eq!(running.ask("GET", "/me", token, &Value::Null).0, 401);

    // One stranger can't take every place.
    for _ in 0..3 {
        running.ask("POST", "/pair", "", &json!({"name": "x"}));
    }
    assert_eq!(
        running.ask("POST", "/pair", "", &json!({"name": "x"})).0,
        429
    );
}

#[test]
fn the_library_is_put_in_order_and_back() {
    let running = Running::new(|books| {
        wav(&books.join("Jane Austen/emma.wav"), "Emma", 60);
        // A title that would clear the terminal.
        wav(&books.join("b/x.wav"), "Dra\u{1b}[2Jcula", 60);
        fs::write(books.join("b/broken.epub"), "not one").unwrap();
    });
    let status = running.ok(&["status"]);
    assert!(
        status.contains("2 with audio") && status.contains("Books/b:"),
        "{status}"
    );
    let found = running.ok(&["books"]);
    assert!(
        found.contains("Emma") && !found.contains('\u{1b}'),
        "{found:?}"
    );
    assert!(running.fails(&["split", "nothing"]).contains("no book"));
    assert!(running.fails(&["split", ""]).contains("say which"));
    running.fails(&["split", "emma"]);

    let before = running.path("Books/Jane Austen/emma.wav");
    assert!(running.ok(&["organize"]).contains("Nothing was moved"));
    assert!(before.exists());
    let logs = running.path("logs");
    let logs = logs.to_str().unwrap();
    let done = running.ok(&["organize", "--apply", "--logs", logs]);
    assert!(done.contains("Done."), "{done}");
    assert!(running.path("Books/Emma/Emma.wav").exists());
    let log = done
        .split("--undo ")
        .nth(1)
        .unwrap()
        .lines()
        .next()
        .unwrap();
    assert!(
        running
            .ok(&["organize", "--undo", log])
            .contains("files back")
    );
    assert!(before.exists());

    let copy = running.ok(&["backup"]);
    assert!(Path::new(copy.trim()).exists());
    wav(&running.path("Books/Persuasion/a.wav"), "Persuasion", 60);
    running.ok(&["scan"]);
    while !running.ok(&["books", "persuasion"]).contains("Persuasion") {
        running.hears(" books");
    }
}

#[test]
fn systemd_hears_how_it_goes() {
    let mut running = Running::new(|_| {});
    running.hears("WATCHDOG=1");
    running.stop();
    running.hears("STOPPING=1");
    assert!(running.server.wait().unwrap().success());
    assert!(!running.path("state/control.sock").exists());
    assert!(running.fails(&["status"]).contains("can't reach pbpd"));
}

#[test]
fn a_wrong_configuration_is_found_before_it_runs() {
    let check = |path: &Path| {
        Command::new(env!("CARGO_BIN_EXE_pbpd"))
            .args(["--check", "--config"])
            .arg(path)
            .output()
            .unwrap()
    };
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../contrib/play-by-play.toml");
    assert!(check(&example).status.success());
    let folder = tempfile::tempdir().unwrap();
    let wrong = folder.path().join("wrong.toml");
    fs::write(&wrong, "nope = 1").unwrap();
    assert!(!check(&wrong).status.success());
}

/// Audiobookshelf's tables, as far as they're read, with two books and two people.
fn audiobookshelf(path: &Path, books: &str, cover: &str) {
    let database = rusqlite::Connection::open(path).unwrap();
    let day = "'2026-12-01 10:00:00.000 +00:00'";
    let sql = format!(
        r#"
        CREATE TABLE libraryItems (id, path, mediaId, mediaType);
        CREATE TABLE books (id, title, subtitle, publisher, publishedYear, language, narrators, genres, isbn, asin,
            description, chapters, duration, coverPath);
        CREATE TABLE authors (id, name);
        CREATE TABLE bookAuthors (bookId, authorId, createdAt);
        CREATE TABLE series (id, name);
        CREATE TABLE bookSeries (bookId, seriesId, sequence, createdAt);
        CREATE TABLE users (id, username, bookmarks);
        CREATE TABLE mediaProgresses (mediaItemId, mediaItemType, userId, currentTime, ebookProgress,
            isFinished, finishedAt, createdAt, updatedAt);
        CREATE TABLE playbackSessions (id, mediaItemId, mediaItemType, userId, timeListening, createdAt, updatedAt);
        CREATE TABLE collections (id, name, description, updatedAt);
        CREATE TABLE collectionBooks (collectionId, bookId, "order");
        CREATE TABLE playlists (id, name, description, updatedAt, userId);
        CREATE TABLE playlistMediaItems (playlistId, mediaItemId, mediaItemType, "order");
        INSERT INTO libraryItems VALUES ('i1', '{books}/emma', 'b1', 'book'), ('i2', '/gone/Dracula', 'b2', 'book');
        INSERT INTO books VALUES
            ('b1', 'Emma', NULL, 'P', '1815', 'en', '["Bob"]', '["Novel"]', NULL, NULL, '<p>About</p>',
             '[{{"title": "One", "start": 0}}, {{"title": "Two", "start": 30}}]', 60, '{cover}'),
            ('b2', 'Dracula', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, 10, '/etc/shadow');
        INSERT INTO authors VALUES ('a1', 'Jane Austen');
        INSERT INTO bookAuthors VALUES ('b1', 'a1', {day});
        INSERT INTO series VALUES ('s1', 'Austen');
        INSERT INTO bookSeries VALUES ('b1', 's1', '4', {day});
        INSERT INTO users VALUES
            ('u1', 'Chris', '[{{"libraryItemId": "i1", "time": 12, "title": "Here", "createdAt": 1764583200000}}]'),
            ('u2', 'guest', NULL);
        INSERT INTO mediaProgresses VALUES
            ('b1', 'book', 'u1', 20, 0, 0, NULL, {day}, {day}),
            ('b1', 'book', 'u2', 0, 0, 1, {day}, {day}, {day});
        INSERT INTO playbackSessions VALUES ('00000000-0000-4000-8000-000000000001', 'b1', 'book', 'u1', 15, {day}, {day});
        INSERT INTO collections VALUES ('00000000-0000-4000-8000-000000000002', 'Best', NULL, {day});
        INSERT INTO collectionBooks VALUES ('00000000-0000-4000-8000-000000000002', 'b1', 1);
        INSERT INTO playlists VALUES ('00000000-0000-4000-8000-000000000003', 'Mine', 'x', {day}, 'u1');
        INSERT INTO playlistMediaItems VALUES ('00000000-0000-4000-8000-000000000003', 'b1', 'book', 1);
        "#
    );
    database.execute_batch(&sql).unwrap();
}

#[test]
fn audiobookshelf_is_taken_over() {
    let running = Running::new(|books| wav(&books.join("emma/a.wav"), "Emma", 60));
    let books = running.path("Books").display().to_string();
    let files = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/files");
    let image = running.path("cover.jpg");
    let cover = pbpd::audio::cover(fs::File::open(files.join("book.m4b")).unwrap(), "m4b");
    fs::write(&image, cover.unwrap()).unwrap();
    let database = running.path("abs.sqlite");
    audiobookshelf(&database, &books, image.to_str().unwrap());
    let import = |more: &[&str]| {
        let mut words = vec!["import-audiobookshelf", database.to_str().unwrap()];
        words.extend(more);
        running.ok(&words)
    };

    let said = import(&["--dry-run"]);
    for line in [
        "Chris is chris here, with a place in 1 books",
        "guest is left out",
        "Not here: Dracula",
        "1 of 2 books are here.",
        "Would take 1 places, 1 bookmarks, 2 collections, 1 listening sessions. Nothing",
    ] {
        assert!(said.contains(line), "{line:?} isn't in {said}");
    }
    let said = import(&["--user", "guest=anna"]);
    assert!(
        said.contains("Took 2 places, 1 bookmarks, 2 collections") && said.contains("1 covers"),
        "{said}"
    );
    // Once is enough.
    assert!(
        import(&["--user", "guest=anna"]).contains("Took 0 places, 0 bookmarks, 0 collections")
    );
    let wrong = [
        "import-audiobookshelf",
        database.to_str().unwrap(),
        "--user",
    ];
    assert!(
        running
            .fails(&[&wrong[..], &["nobody=anna"]].concat())
            .contains("nobody")
    );
    assert!(
        running
            .fails(&[&wrong[..], &["guest=nobody"]].concat())
            .contains("there's no user")
    );

    let token = running.ok(&["add-device", "x", "--user", "chris"]);
    let token = token.trim();
    let book = &running.ask("GET", "/books", token, &Value::Null).1[0];
    let book = running
        .ask(
            "GET",
            &format!("/books/{}", book["id"].as_str().unwrap()),
            token,
            &Value::Null,
        )
        .1;
    assert_eq!(book["progress"]["audio"], 20.0);
    assert_eq!(book["audio"]["chapters"][1]["title"], "Two");
    assert_eq!(book["details"]["series"][0]["number"], "4");
    assert_eq!(book["details"]["year"], 1815);
}

#[test]
fn a_planted_database_doesnt_run_anything() {
    let running = Running::new(|_| {});
    let database = running.path("abs.sqlite");
    audiobookshelf(&database, "/x", "/etc/shadow");
    // A view in place of a table, calling a function when it's read.
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("DROP TABLE users; CREATE VIEW users AS SELECT hex(randomblob(9)) AS id, 'x' AS username, NULL AS bookmarks")
        .unwrap();
    let problem = running.fails(&["import-audiobookshelf", database.to_str().unwrap()]);
    assert!(problem.contains("users"), "{problem}");
}
