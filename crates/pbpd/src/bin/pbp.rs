// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! `pbp`: manages a running server through its control socket.

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use jiff::Timestamp;
use pbpd::{
    audiobookshelf,
    control::{AddDevice, Backup, Shelves},
    files,
    import::{Import, ImportReport},
    lookup::LARGEST_COVER,
    model::*,
    organize::{self, Step},
};
use reqwest::{Client, Method, RequestBuilder};
use serde::de::DeserializeOwned;

/// Prints a line. Titles, paths and problems come from files that could be anyone's, so
/// they don't get to send commands to the terminal of whoever runs this, which is root.
macro_rules! say {
    ($($text:tt)*) => {
        println!("{}", plain(&format!($($text)*)))
    };
}

fn plain(text: &str) -> String {
    text.replace(|c: char| c.is_control() && c != '\n', "\u{fffd}")
}

/// Manage a running pbpd. Run it as root, or as the server's user.
#[derive(Parser)]
#[command(version)]
struct Args {
    /// The server's control socket.
    #[arg(
        short,
        long,
        env = "PBP_CONTROL_SOCKET",
        default_value = "/run/play-by-play/control.sock",
        global = true
    )]
    socket: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// What's in the library, and what the last scan couldn't read.
    Status,
    /// Look for new books now.
    Scan,
    /// Devices waiting for approval.
    Pairings,
    /// Let a device in, by the code it shows.
    Approve {
        code: String,
        /// Whose device it is. Needed with more than one user.
        #[arg(long)]
        user: Option<String>,
    },
    /// Turn a device down.
    Refuse { code: String },
    /// Devices with access.
    Devices,
    /// Make a token for something that can't pair.
    AddDevice {
        name: String,
        #[arg(long)]
        user: Option<String>,
    },
    /// Take a device's access away, by the number `devices` shows.
    Revoke { id: i64 },
    /// Find books by words in their title, series or names.
    Books { words: Vec<String> },
    /// Look a book up on Audible or Open Library.
    Lookup {
        /// The book's id, or words that only fit one.
        book: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        author: Option<String>,
        /// Ask Open Library about an audiobook.
        #[arg(long)]
        open_library: bool,
    },
    /// Take the details `lookup` found.
    Match {
        book: String,
        /// The id `lookup` shows.
        id: String,
        /// Take the cover too.
        #[arg(long)]
        cover: bool,
        /// Take the chapters too. They have to be for the same recording.
        #[arg(long)]
        chapters: bool,
    },
    /// Put an audiobook and an ebook together that a scan didn't match.
    Merge { book: String, other: String },
    /// Make the ebook of a book one of its own.
    Split { book: String },
    /// Bring details, chapters, covers, and everyone's places, bookmarks, collections
    /// and listening time over from Audiobookshelf.
    ///
    /// Do this before organizing the library, while books are where Audiobookshelf
    /// knows them. Stop Audiobookshelf first. It can be run again: whoever has been
    /// in a book here since keeps their place.
    ImportAudiobookshelf {
        /// Its database, such as /var/lib/audiobookshelf/config/absdatabase.sqlite.
        database: PathBuf,
        /// Whose progress is whose here, as THEIRS=OURS. Users with the same name
        /// are matched without.
        #[arg(long = "user", value_name = "THEIRS=OURS")]
        users: Vec<String>,
        /// Only show what would happen.
        #[arg(long)]
        dry_run: bool,
    },
    /// Put the library in order: a folder for each book, in one for its series.
    ///
    /// Shows what it would move; `--apply` moves it. Nobody loses their place.
    Organize {
        #[arg(long)]
        apply: bool,
        /// Put every book in this library, instead of leaving each in its own. Only
        /// works when they're on one file system.
        #[arg(long, value_name = "LIBRARY")]
        into: Option<String>,
        /// Move everything back, by the log an earlier run left.
        #[arg(long, value_name = "LOG", conflicts_with_all = ["apply", "into"])]
        undo: Option<PathBuf>,
        /// Where to keep logs to undo with.
        #[arg(long, default_value = "/var/log/play-by-play")]
        logs: PathBuf,
    },
    /// Write a copy of the database into the server's backups folder.
    Backup {
        /// How many to keep.
        #[arg(long, default_value_t = 14)]
        keep: usize,
    },
}

struct Server(Client);

impl Server {
    fn ask(&self, method: Method, path: &str) -> RequestBuilder {
        self.0.request(method, format!("http://localhost{path}"))
    }

    async fn send(&self, request: RequestBuilder) -> Result<reqwest::Response> {
        let response = request
            .send()
            .await
            .context("can't reach pbpd. Is it running, and are you root?")?;
        if response.status().is_success() {
            return Ok(response);
        }
        let status = response.status();
        match response.json::<ErrorBody>().await {
            Ok(body) => bail!("{}", body.error),
            Err(_) => bail!("the server said {status}"),
        }
    }

    async fn json<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<T> {
        Ok(self.send(request).await?.json().await?)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.json(self.ask(Method::GET, path)).await
    }

    /// The id of a book, given that or words that only fit one.
    async fn find(&self, book: &str) -> Result<String> {
        let found = self.search(book).await?;
        match &found[..] {
            [one] => Ok(one.id.clone()),
            [] => match self
                .get::<Book>(&format!("/api/v1/books/{}", segment(book)))
                .await
            {
                Ok(book) => Ok(book.id),
                Err(_) => bail!("there's no book {book:?}"),
            },
            many => {
                for book in many.iter().take(20) {
                    say!("{}", describe(book));
                }
                bail!("{book:?} fits {} books: say which by its id", many.len());
            }
        }
    }

    async fn search(&self, words: &str) -> Result<Vec<BookSummary>> {
        self.json(
            self.ask(Method::GET, "/api/v1/books")
                .query(&[("q", words)]),
        )
        .await
    }
}

/// Keeps what's typed from being more than one part of an address.
fn segment(text: &str) -> String {
    let encode = |b: u8| {
        if b.is_ascii_alphanumeric() || b == b'-' {
            char::from(b).to_string()
        } else {
            format!("%{b:02X}")
        }
    };
    text.bytes().map(encode).collect()
}

fn length(seconds: f64) -> String {
    let minutes = std::time::Duration::from_secs_f64(seconds.max(0.0)).as_secs() / 60;
    format!("{}h {:02}m", minutes / 60, minutes % 60)
}

fn describe(book: &BookSummary) -> String {
    let mut formats = Vec::new();
    formats.extend(book.duration.map(length));
    formats.extend(book.text_type.clone());
    let authors = book.authors.join(", ");
    format!(
        "{}  {} by {} [{}]",
        book.id,
        book.title,
        authors,
        formats.join(", ")
    )
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    match run(Args::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(problem) => {
            eprintln!("Error: {}", plain(&format!("{problem:#}")));
            ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    let server = Server(Client::builder().unix_socket(args.socket).build()?);
    match args.command {
        Command::Status => status(&server.get("/api/v1/status").await?),
        Command::Scan => {
            server
                .send(server.ask(Method::POST, "/api/v1/scan"))
                .await?;
            say!("Looking. `pbp status` shows how it went.");
        }
        Command::Pairings => {
            let pairings: Vec<Pairing> = server.get("/api/v1/pairings").await?;
            for pairing in &pairings {
                say!("{}  {}", pairing.code, pairing.name);
            }
            if pairings.is_empty() {
                say!("No devices are waiting.");
            }
        }
        Command::Approve { code, user } => {
            let path = format!("/api/v1/pairings/{}", segment(&code));
            server
                .send(server.ask(Method::POST, &path).json(&Approval { user }))
                .await?;
            say!("Approved.");
        }
        Command::Refuse { code } => {
            let path = format!("/api/v1/pairings/{}", segment(&code));
            server.send(server.ask(Method::DELETE, &path)).await?;
            say!("Refused.");
        }
        Command::Devices => {
            for device in server.get::<Vec<Device>>("/api/v1/devices").await? {
                let seen = device
                    .seen
                    .map_or("never".to_owned(), |s| s.strftime("%Y-%m-%d").to_string());
                say!(
                    "{:>4}  {}'s {}, last seen {seen}",
                    device.id,
                    device.user,
                    device.name
                );
            }
        }
        Command::AddDevice { name, user } => {
            let request = server
                .ask(Method::POST, "/control/devices")
                .json(&AddDevice { name, user });
            say!("{}", server.json::<NewDevice>(request).await?.token);
        }
        Command::Revoke { id } => {
            server
                .send(server.ask(Method::DELETE, &format!("/api/v1/devices/{id}")))
                .await?;
            say!("Revoked.");
        }
        Command::Books { words } => {
            for book in server.search(&words.join(" ")).await? {
                say!("{}", describe(&book));
            }
        }
        Command::Lookup {
            book,
            title,
            author,
            open_library,
        } => {
            let id = server.find(&book).await?;
            let mut query = Vec::new();
            query.extend(title.map(|t| ("title", t)));
            query.extend(author.map(|a| ("author", a)));
            query.extend(open_library.then(|| ("source", "open_library".to_owned())));
            let request = server
                .ask(Method::GET, &format!("/api/v1/books/{id}/matches"))
                .query(&query);
            let found: Vec<Candidate> = server.json(request).await?;
            for one in &found {
                let details = &one.details;
                let mut line = format!(
                    "{}  {} by {}",
                    one.id,
                    details.title,
                    details.authors.join(", ")
                );
                if !details.narrators.is_empty() {
                    line += &format!(", read by {}", details.narrators.join(", "));
                }
                line += &details.year.map_or(String::new(), |y| format!(" ({y})"));
                line += &one
                    .duration
                    .map_or(String::new(), |d| format!(", {}", length(d)));
                say!("{line}");
            }
            if found.is_empty() {
                say!("Nothing like it. Try --title and --author.");
            }
        }
        Command::Match {
            book,
            id,
            cover,
            chapters,
        } => {
            let book = server.find(&book).await?;
            // Open Library's works are OL…W; an ASIN is ten characters.
            let work = id.starts_with("OL") && id.ends_with('W') && id.len() != 10;
            let source = if work {
                Source::OpenLibrary
            } else {
                Source::Audible
            };
            let body = MatchRequest {
                source,
                id,
                cover,
                chapters,
            };
            let request = server
                .ask(Method::POST, &format!("/api/v1/books/{book}/match"))
                .json(&body);
            let book: Book = server.json(request).await?;
            say!(
                "It's now {} by {}.",
                book.details.title,
                book.details.authors.join(", ")
            );
        }
        Command::Merge { book, other } => {
            let (book, other) = (server.find(&book).await?, server.find(&other).await?);
            let request = server.ask(Method::POST, &format!("/api/v1/books/{book}/merge"));
            let book: Book = server.json(request.json(&MergeRequest { other })).await?;
            let by = match book.matched_by {
                Some(MatchedBy::Chapters) => "by their chapters",
                _ => "only by length, so switching between them can be pages off",
            };
            say!("They're one book now, matched {by}.");
        }
        Command::Split { book } => {
            let book = server.find(&book).await?;
            let request = server.ask(Method::POST, &format!("/api/v1/books/{book}/split"));
            say!(
                "The ebook is now {}.",
                server.json::<Book>(request).await?.id
            );
        }
        Command::ImportAudiobookshelf {
            database,
            users,
            dry_run,
        } => {
            import(&server, &database, &users, dry_run).await?;
        }
        Command::Organize {
            apply,
            into,
            undo,
            logs,
        } => {
            let shelves: Shelves = server.get("/control/organize").await?;
            let done = match undo {
                Some(log) => take_back(&shelves, &log),
                None => organize(&shelves, into.as_deref(), apply.then_some(&logs)),
            };
            // Scans wait for this, also after a problem.
            server
                .send(server.ask(Method::DELETE, "/control/organize"))
                .await?;
            done?;
        }
        Command::Backup { keep } => {
            let request = server
                .ask(Method::POST, "/control/backup")
                .json(&Backup { keep });
            say!("{}", server.json::<PathBuf>(request).await?.display());
        }
    }
    Ok(())
}

fn status(status: &Status) {
    say!("pbpd {}", status.version);
    say!(
        "{} books: {} with audio, {} with text, {} with both",
        status.books,
        status.audiobooks,
        status.ebooks,
        status.both
    );
    say!("Users: {}", status.users.join(", "));
    match status.scanned {
        _ if status.scanning => say!("Scanning now"),
        Some(at) => say!("Last scanned {}", at.strftime("%Y-%m-%d %H:%M UTC")),
        None => say!("Not scanned yet"),
    }
    if !status.problems.is_empty() {
        say!("Couldn't be read:");
        for problem in &status.problems {
            say!("  {problem}");
        }
    }
}

async fn import(server: &Server, database: &Path, users: &[String], dry_run: bool) -> Result<()> {
    let ours = server.get::<Status>("/api/v1/status").await?.users;
    let mut library = audiobookshelf::read(database)?;
    let mut names: HashMap<String, String> = HashMap::new();
    for pair in users {
        let (theirs, here) = pair.split_once('=').context("--user is THEIRS=OURS")?;
        if !library.users.contains_key(theirs) {
            bail!("nobody called {theirs} has anything to bring over in Audiobookshelf");
        }
        if !ours.iter().any(|u| u == here) {
            bail!(
                "there's no user {here} here. There are: {}",
                ours.join(", ")
            );
        }
        names.insert(theirs.to_owned(), here.to_owned());
    }
    for theirs in library.users.keys() {
        if let Some(same) = ours.iter().find(|u| u.eq_ignore_ascii_case(theirs)) {
            names.entry(theirs.clone()).or_insert_with(|| same.clone());
        }
    }
    for (theirs, books) in &library.users {
        match names.get(theirs) {
            Some(here) => say!("{theirs} is {here} here, with a place in {books} books"),
            None => say!(
                "{theirs} is left out, with a place in {books} books: use --user {theirs}=SOMEONE"
            ),
        }
    }
    for book in &mut library.books {
        book.progress.retain(|p| names.contains_key(&p.user));
        for progress in &mut book.progress {
            progress.user = names[&progress.user].clone();
        }
        book.bookmarks.retain(|b| names.contains_key(&b.user));
        for bookmark in &mut book.bookmarks {
            bookmark.user = names[&bookmark.user].clone();
        }
        book.sessions.retain(|s| names.contains_key(&s.user));
        for session in &mut book.sessions {
            session.user = names[&session.user].clone();
        }
    }
    library
        .collections
        .retain(|c| c.user.as_ref().is_none_or(|u| names.contains_key(u)));
    for list in &mut library.collections {
        list.user = list.user.as_ref().map(|u| names[u].clone());
    }
    let status: Status = server.get("/api/v1/status").await?;
    let shared_owner = status.admins.first().or(ours.first()).cloned();

    let import = Import {
        books: library.books,
        collections: library.collections,
        shared_owner: shared_owner.unwrap_or_default(),
        dry_run,
    };
    let request = server.ask(Method::POST, "/control/import").json(&import);
    let report: ImportReport = server.json(request).await?;
    let (mut found, mut places, mut covers) = (0, 0, 0);
    let (mut bookmarks, mut sessions) = (0, 0);
    for ((book, result), cover) in import.books.iter().zip(&report.books).zip(&library.covers) {
        let Some(id) = &result.book else {
            say!("Not here: {} ({})", book.details.title, book.path);
            continue;
        };
        found += 1;
        places += result.progress.len();
        bookmarks += result.bookmarks;
        sessions += result.sessions;
        for problem in &result.problems {
            say!("{}: {problem}", book.details.title);
        }
        // Those next to the book are found by scans.
        let cover = cover.as_ref().filter(|c| !c.starts_with(&book.path));
        if let Some(path) = cover.filter(|_| !dry_run) {
            match bring_cover(server, id, path).await {
                Ok(new) => covers += usize::from(new),
                Err(e) => say!("{}: its cover: {e:#}", book.details.title),
            }
        }
    }
    for problem in &report.problems {
        say!("{problem}");
    }
    let total = import.books.len();
    let lists = report.collections;
    say!("{found} of {total} books are here.");
    say!(
        "{} {places} places, {bookmarks} bookmarks, {lists} collections, {sessions} listening \
         sessions{}",
        if dry_run { "Would take" } else { "Took" },
        if dry_run {
            ". Nothing was changed.".to_owned()
        } else {
            format!(" and {covers} covers.")
        }
    );
    Ok(())
}

/// Sets a cover, unless it's the one the book has.
async fn bring_cover(server: &Server, id: &str, path: &Path) -> Result<bool> {
    // The database says where it is, so it could be anything.
    let image = files::read(path, LARGEST_COVER).with_context(|| path.display().to_string())?;
    let address = format!("/api/v1/books/{id}/cover");
    if let Ok(now) = server.send(server.ask(Method::GET, &address)).await
        && now.bytes().await? == image
    {
        return Ok(false);
    }
    server
        .send(server.ask(Method::PUT, &address).body(image))
        .await?;
    Ok(true)
}

/// Shows a path as it is in its library.
fn short<'a>(path: &'a Path, shelves: &Shelves) -> std::path::Display<'a> {
    let root = shelves.libraries.values().find(|r| path.starts_with(r));
    let inside = root.and_then(|r| path.strip_prefix(r).ok());
    inside.unwrap_or(path).display()
}

fn organize(shelves: &Shelves, into: Option<&str>, logs: Option<&PathBuf>) -> Result<()> {
    let plan = organize::plan(&shelves.books, &shelves.libraries, into)?;
    for step in &plan.steps {
        match step {
            Step::Move { from, to } => {
                say!("{}\n  -> {}", short(from, shelves), short(to, shelves))
            }
            Step::Write { path, .. } => say!("new: {}", short(path, shelves)),
        }
    }
    for (path, why) in &plan.skipped {
        say!("Left alone: {}: {why}", short(path, shelves));
    }
    let moves = plan
        .steps
        .iter()
        .filter(|s| matches!(s, Step::Move { .. }))
        .count();
    say!(
        "{} in place, {moves} files to move, {} left alone",
        plan.in_place,
        plan.skipped.len()
    );
    if plan.steps.is_empty() {
        return Ok(());
    }
    let Some(logs) = logs else {
        say!("Nothing was moved. Run it again with --apply to do this.");
        return Ok(());
    };
    fs::create_dir_all(logs).with_context(|| format!("making {}", logs.display()))?;
    let log = logs.join(
        Timestamp::now()
            .strftime("organize-%Y%m%dT%H%M%SZ.log")
            .to_string(),
    );
    let mut file =
        fs::File::create_new(&log).with_context(|| format!("making {}", log.display()))?;
    let roots: Vec<PathBuf> = shelves.libraries.values().cloned().collect();
    let done = organize::apply(&plan.steps, &roots, &mut file);
    say!(
        "To move everything back: pbp organize --undo {}",
        log.display()
    );
    done?;
    say!("Done.");
    Ok(())
}

fn take_back(shelves: &Shelves, log: &Path) -> Result<()> {
    let text = fs::read_to_string(log).with_context(|| format!("reading {}", log.display()))?;
    let roots: Vec<PathBuf> = shelves.libraries.values().cloned().collect();
    let (moved, left) = organize::undo(&text, &roots)?;
    for path in &left {
        say!(
            "Left alone, as something else is where it was: {}",
            path.display()
        );
    }
    say!("Moved {moved} files back.");
    Ok(())
}
