// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Takes in new books from clients.
//!
//! Files arrive in a hidden folder in the library, which scans skip, and can be
//! sent in parts. Once they're all there and can be read, they're renamed into the
//! folder `organize` would give the book. Nothing there is ever overwritten, and
//! this is the only thing the server writes to a library.

use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, DirBuilder, File, OpenOptions, TryLockError},
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    app::App,
    audio,
    db::{Answer, OnDisk, Refusal},
    details::{self, Edits},
    files::{self, Library},
    model::{Details, Format, Upload, UploadFile, UploadRequest},
    organize::{book_format, names, person, safe},
    scan,
};

/// The most files in one upload.
const MOST_FILES: usize = 2000;
/// The most uploads that aren't finished.
const MOST_UPLOADS: usize = 100;
/// The largest file.
const LARGEST: u64 = 20 * 1024 * 1024 * 1024;
/// Uploads nobody finished are deleted after this long without anything new.
const KEPT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

pub struct Uploads {
    /// The library's name.
    pub library: String,
    root: PathBuf,
}

/// Kept next to the files, so that an upload survives a restart.
#[derive(Serialize, Deserialize)]
struct Manifest {
    files: Vec<Expected>,
    details: Edits,
    book: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Expected {
    name: String,
    size: u64,
}

/// What was added, and what to do once a scan has found it.
struct Placed {
    file: PathBuf,
    details: Edits,
    book: Option<String>,
}

fn invalid<T>(problem: impl Into<String>) -> Answer<T> {
    Ok(Err(Refusal::Invalid(problem.into())))
}

fn conflict<T>(problem: impl Into<String>) -> Answer<T> {
    Ok(Err(Refusal::Conflict(problem.into())))
}

fn is_extra(name: &str) -> bool {
    let extension = audio::extension(Path::new(name));
    name == "metadata.json" || matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp" | "opf")
}

impl Uploads {
    pub fn new(library: &str, root: &Path) -> Uploads {
        Uploads {
            library: library.to_owned(),
            root: root.to_owned(),
        }
    }

    fn staging(&self) -> PathBuf {
        self.root.join(".play-by-play")
    }

    /// An upload's folder, if that's the id of one.
    fn folder(&self, id: &str) -> Option<PathBuf> {
        // Also keeps an id from being a path to somewhere else.
        let id = Uuid::parse_str(id).ok()?;
        let folder = self.staging().join(id.to_string());
        folder.is_dir().then_some(folder)
    }

    fn manifest(&self, folder: &Path) -> Result<Manifest> {
        Ok(serde_json::from_slice(&fs::read(
            folder.join("upload.json"),
        )?)?)
    }

    fn describe(&self, folder: &Path) -> Result<Upload> {
        let files = self.manifest(folder)?.files.into_iter();
        Ok(Upload {
            id: folder
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            files: files
                .map(|file| UploadFile {
                    received: fs::metadata(folder.join("files").join(&file.name))
                        .map_or(0, |m| m.len()),
                    name: file.name,
                    size: file.size,
                })
                .collect(),
        })
    }

    pub fn list(&self) -> Result<Vec<Upload>> {
        let Ok(entries) = fs::read_dir(self.staging()) else {
            return Ok(Vec::new());
        };
        let mut all = Vec::new();
        for entry in entries {
            // One without a manifest was never answered, and is cleaned up later.
            all.extend(self.describe(&entry?.path()).ok());
        }
        Ok(all)
    }

    pub fn get(&self, id: &str) -> Answer<Upload> {
        match self.folder(id) {
            Some(folder) => Ok(Ok(self.describe(&folder)?)),
            None => Ok(Err(Refusal::NotFound)),
        }
    }

    /// Makes room for an upload.
    pub fn start(&self, request: UploadRequest, known: &[OnDisk]) -> Answer<Upload> {
        if request.files.len() > MOST_FILES {
            return invalid("that's too many files");
        }
        // Each keeps room in the library for a week.
        if self.list()?.len() >= MOST_UPLOADS {
            return conflict("there are too many unfinished uploads: finish or delete some");
        }
        let mut names = HashSet::new();
        let mut files = Vec::new();
        for file in request.files {
            let name = safe(&file.name);
            if name.is_empty() || (book_format(Path::new(&name)).is_none() && !is_extra(&name)) {
                return invalid(format!(
                    "{:?} isn't an audio file, an ebook or a cover",
                    file.name
                ));
            }
            if !names.insert(name.to_lowercase()) {
                return invalid(format!("there are two files called {name}"));
            }
            if !(1..=LARGEST).contains(&file.size) {
                return invalid(format!("{name} is empty or too large"));
            }
            files.push(Expected {
                name,
                size: file.size,
            });
        }
        if !files
            .iter()
            .any(|f| book_format(Path::new(&f.name)).is_some())
        {
            return invalid("there's no audio file or ebook in it");
        }
        let any = Details {
            title: "-".into(),
            ..Details::default()
        };
        if let Err(problem) = any.with(&request.details) {
            return invalid(problem.to_string());
        }
        if let Some(book) = &request.book
            && !known.iter().any(|k| k.book == *book)
        {
            return Ok(Err(Refusal::NotFound));
        }
        // An empty folder is where it's mounted, not the library.
        let visible = |e: std::io::Result<fs::DirEntry>| {
            e.is_ok_and(|e| !e.file_name().as_encoded_bytes().starts_with(b"."))
        };
        let empty = !fs::read_dir(&self.root)?.any(visible);
        if empty && known.iter().any(|k| k.library == self.library) {
            return conflict("the library is empty: isn't it mounted?");
        }

        let id = Uuid::new_v4().to_string();
        let folder = self.staging().join(&id);
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(folder.join("files"))?;
        let manifest = Manifest {
            files,
            details: request.details,
            book: request.book,
        };
        fs::write(folder.join("upload.json"), serde_json::to_vec(&manifest)?)?;
        Ok(Ok(self.describe(&folder)?))
    }

    /// Opens a file to go on with at `offset`, and says how much is still to come.
    /// It's locked until it's closed.
    pub fn open(&self, id: &str, index: usize, offset: u64) -> Answer<(File, u64)> {
        let Some(folder) = self.folder(id) else {
            return Ok(Err(Refusal::NotFound));
        };
        let Some(expected) = self.manifest(&folder)?.files.into_iter().nth(index) else {
            return Ok(Err(Refusal::NotFound));
        };
        let path = folder.join("files").join(expected.name);
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return conflict("that file is being sent already"),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
        let received = file.metadata()?.len();
        if offset > received {
            return conflict(format!(
                "only {received} bytes of it are here: go on from there"
            ));
        }
        // Sent again from earlier on, in case the last part was damaged.
        file.set_len(offset)?;
        Ok(Ok((file, expected.size.saturating_sub(offset))))
    }

    pub fn delete(&self, id: &str) -> Result<bool> {
        match self.folder(id) {
            Some(folder) => {
                fs::remove_dir_all(folder)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Deletes uploads that were given up on.
    pub fn clean(&self) {
        let Ok(entries) = fs::read_dir(self.staging()) else {
            return;
        };
        for folder in entries.filter_map(|e| Some(e.ok()?.path())) {
            let mut all = vec![folder.clone(), folder.join("files")];
            let files = fs::read_dir(folder.join("files")).into_iter().flatten();
            all.extend(files.filter_map(|e| Some(e.ok()?.path())));
            let newest = all
                .iter()
                .filter_map(|p| fs::metadata(p).ok()?.modified().ok())
                .max();
            let age = newest.and_then(|n| SystemTime::now().duration_since(n).ok());
            if age.is_some_and(|age| age > KEPT) {
                match fs::remove_dir_all(&folder) {
                    Ok(()) => info!("deleted an unfinished upload"),
                    Err(e) => warn!("{}: {e}", folder.display()),
                }
            }
        }
        // Fails while there are others.
        let _ = fs::remove_dir(self.staging());
    }

    /// Reads what arrived and moves it into place. The library has to be held.
    fn place(&self, id: &str, known: &[OnDisk]) -> Answer<Placed> {
        let Some(folder) = self.folder(id) else {
            return Ok(Err(Refusal::NotFound));
        };
        let missing = self
            .describe(&folder)?
            .files
            .into_iter()
            .find(|f| f.received != f.size);
        if let Some(file) = missing {
            return conflict(format!("{} hasn't arrived whole", file.name));
        }
        let manifest = self.manifest(&folder)?;
        let from = folder.join("files");
        let found = scan::folder(&from);
        let formats: Vec<Format> = found.iter().map(|f| f.format).collect();
        if formats.iter().filter(|f| **f == Format::Text).count() > 1 {
            return invalid("those are several ebooks: send each on its own");
        }
        let mut said = Details::default();
        for one in &found {
            match scan::read(&from, one) {
                Ok(scanned) => said = said.or(scanned.details),
                Err(e) => return invalid(format!("it can't be read: {e:#}")),
            }
        }
        let books: Vec<&Expected> = manifest
            .files
            .iter()
            .filter(|f| book_format(Path::new(&f.name)).is_some())
            .collect();
        if said.title.is_empty()
            && let [only] = books[..]
        {
            said.title = details::from_path(Path::new(&only.name), true).title;
        }
        let Ok(said) = said.with(&manifest.details) else {
            return invalid("its files don't say what it's called: send its title");
        };

        // The book here it's another format of: the one named, or one like it.
        let mut here: BTreeMap<&str, Vec<&OnDisk>> = BTreeMap::new();
        for edition in known {
            here.entry(&edition.book).or_default().push(edition);
        }
        let lacks = |all: &[&OnDisk]| !all.iter().any(|e| formats.contains(&e.format));
        let other = match &manifest.book {
            Some(book) => match here.get(book.as_str()) {
                None => return Ok(Err(Refusal::NotFound)),
                Some(all) if !lacks(all) => return invalid("that book has this format already"),
                Some(all) => Some(all),
            },
            None => here
                .values()
                .find(|all| lacks(all) && all[0].details.same_book(&said)),
        };
        let called = other.map_or(&said, |all| &all[0].details);
        let theirs = other.into_iter().flatten().find(|e| {
            e.library == self.library && !e.files.contains(&e.path) && e.path != self.root
        });
        let to = match theirs {
            Some(edition) => edition.path.clone(),
            None => match self.new_folder(called) {
                Some(folder) => folder,
                None => return invalid("another book has the same title, author and narrator"),
            },
        };
        let title = names(called)
            .map(|(_, _, title)| title)
            .context("it has a title")?;

        // Called as `organize` would.
        let of = |format| {
            books
                .iter()
                .filter(move |f| book_format(Path::new(&f.name)) == Some(format))
        };
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for file in &manifest.files {
            let path = Path::new(&file.name);
            let format = book_format(path);
            let alone = match format {
                Some(Format::Audio) => of(Format::Audio).count() == 1,
                Some(Format::Text) => {
                    let same = |f: &&&Expected| {
                        audio::extension(Path::new(&f.name)) == audio::extension(path)
                    };
                    of(Format::Text).filter(same).count() == 1
                }
                None => false,
            };
            let name = if alone {
                format!("{title}.{}", audio::extension(path))
            } else {
                file.name.clone()
            };
            let target = to.join(name);
            if target.symlink_metadata().is_ok() {
                // The cover that's there stays.
                if format.is_none() {
                    continue;
                }
                return conflict(format!("there's a {} in its folder already", file.name));
            }
            moves.push((from.join(&file.name), target));
        }
        self.make_moves(&moves)?;
        fs::remove_dir_all(&folder)?;
        let book = moves.iter().find(|(from, _)| book_format(from).is_some());
        Ok(Ok(Placed {
            file: book.context("it has a book in it")?.1.clone(),
            details: manifest.details,
            book: manifest.book,
        }))
    }

    /// A folder for a new book that no other is in.
    fn new_folder(&self, details: &Details) -> Option<PathBuf> {
        let (series, prefix, title) = names(details)?;
        let plain = format!("{prefix}{title}");
        let author = person(&details.authors).map(|a| format!("{plain} ({a})"));
        let narrator = author
            .as_ref()
            .zip(person(&details.narrators))
            .map(|(name, n)| format!("{name} {{{n}}}"));
        let all = [Some(plain), author, narrator].into_iter().flatten();
        let mut all = all.map(|name| self.root.join(&series).join(name));
        // One with only folders in it is a series called the same.
        all.find(|folder| {
            let mut entries = fs::read_dir(folder).into_iter().flatten().flatten();
            !entries.any(|e| e.file_type().is_ok_and(|t| !t.is_dir()))
        })
    }

    /// Makes all of the moves, or none.
    fn make_moves(&self, moves: &[(PathBuf, PathBuf)]) -> Result<()> {
        // Whoever can read the library can read these.
        let mode = fs::metadata(&self.root)?.permissions().mode() & 0o666;
        let library = Library::open(&self.root)?;
        for (done, (from, to)) in moves.iter().enumerate() {
            let step = || -> std::io::Result<()> {
                let file = files::open(from)?;
                file.set_permissions(fs::Permissions::from_mode(mode))?;
                file.sync_all()?;
                library.take(&library, from, to)
            };
            if let Err(e) = step() {
                for (from, to) in &moves[..done] {
                    let _ = library.take(&library, to, from);
                }
                library.tidy(to);
                return Err(e).with_context(|| format!("moving {}", to.display()));
            }
        }
        Ok(())
    }
}

/// Puts an upload in the library, and returns the book it's in.
pub async fn finish(app: &Arc<App>, id: &str) -> Answer<String> {
    let Some(held) = app.hold_library().await else {
        return conflict("the library is being organized: try again later");
    };
    let worker = app.clone();
    let id = id.to_owned();
    let place = move || {
        let uploads = worker.uploads.as_ref().context("uploads are off")?;
        let known = worker.db().on_disk()?;
        uploads.place(&id, &known)
    };
    let placed = match tokio::task::spawn_blocking(place).await?? {
        Ok(placed) => placed,
        Err(refusal) => return Ok(Err(refusal)),
    };
    drop(held);
    app.scan().await;
    let mut db = app.db();
    let found = db
        .on_disk()?
        .into_iter()
        .find(|e| e.files.contains(&placed.file));
    let mut book = found.context("a scan didn't find the upload")?.book;
    if let Some(wanted) = placed.book.filter(|b| *b != book) {
        match db.merge(&wanted, &book)? {
            Ok(()) => book = wanted,
            Err(refusal) => return Ok(Err(refusal)),
        }
    }
    if !placed.details.is_empty() {
        return Ok(db.edit(&book, placed.details)?.map(|()| book));
    }
    Ok(Ok(book))
}
