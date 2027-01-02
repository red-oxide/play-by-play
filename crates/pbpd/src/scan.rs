// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Finds books in the library folders.
//!
//! As in Audiobookshelf, a folder with audio in it is one book, with the folders
//! of its discs, and so is each file right in the library. Ebooks with names of
//! their own are books of their own, unless they share a folder with audio.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Seek, SeekFrom},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::{
    audio,
    db::{Db, Known},
    details, epub, files,
    model::{Chapter, Cover, Details, File, Format, Scanned},
};

/// Ebook types, the best to read first.
pub const TEXT_TYPES: [&str; 8] = ["epub", "azw3", "mobi", "azw", "fb2", "pdf", "cbz", "cbr"];
/// Folders deeper than this aren't looked into.
const DEEPEST: usize = 12;

/// A book's files, not read yet.
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// The folder, or the file when the book is just that.
    pub path: PathBuf,
    pub format: Format,
    pub files: Vec<PathBuf>,
    /// Images and metadata next to them.
    extras: Vec<PathBuf>,
    /// Changes when any of the files does.
    pub stamp: String,
}

#[derive(Default)]
pub struct Walk {
    pub found: Vec<Found>,
    /// Folders that couldn't be read, so what was in them isn't gone.
    pub unreadable: Vec<PathBuf>,
}

#[derive(Default)]
struct Folder {
    audio: Vec<PathBuf>,
    text: Vec<PathBuf>,
    extras: Vec<PathBuf>,
    folders: Vec<PathBuf>,
}

fn list(path: &Path) -> std::io::Result<Folder> {
    let mut folder = Folder::default();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(['.', '@', '#']) {
            continue;
        }
        let path = entry.path();
        let extension = audio::extension(&path);
        // Links aren't followed: one could lead out of the library or in circles.
        let kind = entry.file_type()?;
        if kind.is_dir() {
            folder.folders.push(path);
        } else if !kind.is_file() {
        } else if audio::mime(&path).is_some() {
            folder.audio.push(path);
        } else if TEXT_TYPES.contains(&extension.as_str()) {
            folder.text.push(path);
        } else if matches!(extension.as_str(), "jpg" | "jpeg" | "png" | "webp" | "opf")
            || name == "metadata.json"
        {
            folder.extras.push(path);
        }
    }
    // For the same choice of cover every time.
    folder.extras.sort();
    Ok(folder)
}

/// "CD 1", "Disc 02" and the like.
fn is_disc(path: &Path) -> bool {
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    ["cd", "disc", "disk"].iter().any(|word| {
        let number = name
            .strip_prefix(word)
            .map(|n| n.trim_matches([' ', '-', '_', '.']));
        number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn stem(path: &Path) -> String {
    path.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase()
}

fn stamp(files: &[PathBuf], extras: &[PathBuf]) -> Result<String> {
    let mut hash = Sha256::new();
    let mut all: Vec<&PathBuf> = files.iter().chain(extras).collect();
    all.sort();
    for file in all {
        let data = fs::metadata(file)?;
        let changed = data
            .modified()?
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        hash.update(file.file_name().unwrap_or_default().as_encoded_bytes());
        hash.update(format!("\0{}\0{}\0", data.len(), changed.as_nanos()));
    }
    Ok(hex(&hash.finalize())[..32].to_owned())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lists the books in a library, without reading them.
pub fn walk(root: &Path) -> Result<Walk> {
    let mut walk = Walk::default();
    // The library itself has to be readable; folders in it may fail.
    let top = list(root).with_context(|| format!("reading {}", root.display()))?;
    for file in &top.audio {
        walk.add(
            file,
            Format::Audio,
            vec![file.clone()],
            beside(file, &top.extras),
        );
    }
    for (path, files) in by_name(&top.text) {
        let extras = beside(&path, &top.extras);
        walk.add(&path, Format::Text, files, extras);
    }
    for folder in top.folders {
        walk.folder(folder, 1);
    }
    Ok(walk)
}

/// The book in a folder, in each format it's in. Folders in it aren't looked into.
pub fn folder(path: &Path) -> Vec<Found> {
    let mut walk = Walk::default();
    walk.folder(path.to_owned(), DEEPEST);
    walk.found
}

/// The extras named like a file.
fn beside(file: &Path, extras: &[PathBuf]) -> Vec<PathBuf> {
    extras
        .iter()
        .filter(|e| stem(e) == stem(file))
        .cloned()
        .collect()
}

/// Ebooks grouped by name, as one can be there in several types. Each group is
/// called after its best type.
fn by_name(files: &[PathBuf]) -> Vec<(PathBuf, Vec<PathBuf>)> {
    let mut names: BTreeMap<String, Vec<PathBuf>> = BTreeMap::new();
    for file in files {
        names.entry(stem(file)).or_default().push(file.clone());
    }
    let groups = names.into_values().map(|mut files| {
        best_first(&mut files);
        (files[0].clone(), files)
    });
    groups.collect()
}

fn best_first(files: &mut [PathBuf]) {
    files.sort_by_key(|f| {
        let extension = audio::extension(f);
        (TEXT_TYPES.iter().position(|t| *t == extension), f.clone())
    });
}

impl Walk {
    fn add(&mut self, path: &Path, format: Format, files: Vec<PathBuf>, extras: Vec<PathBuf>) {
        match stamp(&files, &extras) {
            Ok(stamp) => self.found.push(Found {
                path: path.to_owned(),
                format,
                files,
                extras,
                stamp,
            }),
            // Gone since it was listed, or not ours to read.
            Err(e) => {
                warn!("{}: {e:#}", path.display());
                self.unreadable.push(path.to_owned());
            }
        }
    }

    fn folder(&mut self, path: PathBuf, depth: usize) {
        let mut folder = match list(&path) {
            Ok(folder) => folder,
            Err(e) => {
                warn!("{}: {e}", path.display());
                self.unreadable.push(path);
                return;
            }
        };
        let (discs, folders): (Vec<_>, Vec<_>) =
            folder.folders.iter().cloned().partition(|f| is_disc(f));
        for disc in discs {
            match list(&disc) {
                Ok(disc) => {
                    folder.audio.extend(disc.audio);
                    folder.extras.extend(disc.extras);
                }
                // Without one of its discs it isn't the whole book.
                Err(e) => {
                    warn!("{}: {e}", disc.display());
                    self.unreadable.push(path);
                    return;
                }
            }
        }
        let names: HashSet<String> = folder.text.iter().map(|f| stem(f)).collect();
        if !folder.text.is_empty() && (names.len() == 1 || !folder.audio.is_empty()) {
            best_first(&mut folder.text);
            self.add(&path, Format::Text, folder.text, folder.extras.clone());
        } else {
            for (file, files) in by_name(&folder.text) {
                let extras = beside(&file, &folder.extras);
                self.add(&file, Format::Text, files, extras);
            }
        }
        if !folder.audio.is_empty() {
            self.add(&path, Format::Audio, folder.audio, folder.extras);
        }
        if depth < DEEPEST {
            for folder in folders {
                self.folder(folder, depth + 1);
            }
        }
    }
}

/// Tells a book that was moved or renamed from a new one.
pub fn fingerprint(found: &Found) -> Result<String> {
    const SAMPLE: u64 = 64 * 1024;
    let mut files = found.files.clone();
    files.sort_by(|a, b| details::natural(&a.to_string_lossy(), &b.to_string_lossy()));
    let mut hash = Sha256::new();
    hash.update(format!("{} {}", found.format.name(), files.len()));
    let mut file = files::open(&files[0])?;
    let size = file.metadata()?.len();
    hash.update(size.to_le_bytes());
    for start in [0, size.saturating_sub(SAMPLE)] {
        file.seek(SeekFrom::Start(start))?;
        let mut sample = Vec::new();
        (&mut file).take(SAMPLE).read_to_end(&mut sample)?;
        hash.update(&sample);
    }
    Ok(hex(&hash.finalize()))
}

/// Reads a book's files.
/// A parser that panics over a file is a problem with that file, not with the scan.
pub fn read(root: &Path, found: &Found) -> Result<Scanned> {
    let read = AssertUnwindSafe(|| read_files(root, found));
    catch_unwind(read).unwrap_or_else(|_| anyhow::bail!("reading it failed; the log says where"))
}

fn read_files(root: &Path, found: &Found) -> Result<Scanned> {
    let mut scanned = match found.format {
        Format::Audio => read_audio(found)?,
        Format::Text => read_text(found)?,
    };
    let extra = |wanted: &dyn Fn(&Path) -> bool| found.extras.iter().find(|e| wanted(e));
    let mut said = Details::default();
    if let Some(json) = extra(&|e| e.ends_with("metadata.json")) {
        said = text(json)
            .ok()
            .and_then(|t| details::from_json(&t))
            .unwrap_or_default();
    }
    if let Some(opf) = extra(&|e| audio::extension(e) == "opf") {
        match text(opf)
            .map_err(Into::into)
            .and_then(|t| epub::from_opf(&t))
        {
            Ok(opf) => said = said.or(opf),
            Err(e) => warn!("{}: {e:#}", opf.display()),
        }
    }
    let relative = found.path.strip_prefix(root).unwrap_or(&found.path);
    let is_file = found.files.contains(&found.path);
    let folders = details::from_path(relative, is_file);
    let without = said.or(scanned.details).within_reason();
    scanned.details = without.clone().or(folders);
    scanned.from_folders = scanned.details.beyond(&without);

    let image = |e: &Path| audio::extension(e) != "opf" && !e.ends_with("metadata.json");
    let named = |e: &Path| image(e) && matches!(stem(e).as_str(), "cover" | "folder" | "front");
    if let Some(cover) = extra(&named).or_else(|| extra(&image)) {
        scanned.cover = Some(Cover {
            path: cover.clone(),
            version: String::new(),
        });
    }
    if let Some(cover) = &mut scanned.cover {
        cover.version = found.stamp[..12].to_owned();
    }
    Ok(scanned)
}

/// A file of metadata next to a book.
fn text(path: &Path) -> std::io::Result<String> {
    let bytes = files::read(path, 8 * 1024 * 1024)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn file(path: &Path) -> Result<File> {
    Ok(File {
        path: path.to_owned(),
        name: path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        size: fs::metadata(path)?.len(),
        start: 0.0,
        duration: 0.0,
    })
}

fn read_audio(found: &Found) -> Result<Scanned> {
    let mut parts = Vec::new();
    for path in &found.files {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let info = audio::read(files::open(path)?, &audio::extension(path))
            .with_context(|| name.into_owned())?;
        parts.push((file(path)?, info));
    }
    parts.sort_by(|(a, _), (b, _)| {
        details::natural(&a.path.to_string_lossy(), &b.path.to_string_lossy())
    });
    // Track numbers are only worth more than names when they're complete.
    let tracks: HashSet<_> = parts.iter().filter_map(|(_, i)| i.tags.track()).collect();
    if tracks.len() == parts.len() {
        parts.sort_by_key(|(_, i)| i.tags.track());
    }

    let mut scanned = Scanned {
        details: parts[0].1.tags.details(),
        cover: parts.iter().find(|(_, i)| i.has_cover).map(|(f, _)| Cover {
            path: f.path.clone(),
            version: String::new(),
        }),
        ..Scanned::default()
    };
    let several = parts.len() > 1;
    let titles: HashSet<_> = parts.iter().filter_map(|(_, i)| i.tags.title()).collect();
    let titled = titles.len() == parts.len();
    for (mut file, info) in parts {
        let start = scanned.duration;
        if info.chapters.is_empty() && several {
            let title = info.tags.title().filter(|_| titled);
            let name = Path::new(&file.name).file_stem().unwrap_or_default();
            scanned.chapters.push(Chapter {
                title: title.map_or_else(|| name.to_string_lossy().into_owned(), str::to_owned),
                start,
            });
        }
        let chapters = info.chapters.into_iter();
        scanned.chapters.extend(chapters.map(|c| Chapter {
            start: c.start + start,
            ..c
        }));
        file.start = start;
        file.duration = info.duration;
        scanned.duration += info.duration;
        scanned.files.push(file);
    }
    Ok(scanned)
}

fn read_text(found: &Found) -> Result<Scanned> {
    let path = &found.files[0];
    let mut scanned = Scanned {
        files: vec![file(path)?],
        ..Scanned::default()
    };
    if audio::extension(path) == "epub" {
        let book = epub::read(files::open(path)?)?;
        scanned.details = book.details;
        scanned.text = Some(book.index);
        scanned.cover = book.has_cover.then(|| Cover {
            path: path.clone(),
            version: String::new(),
        });
    }
    Ok(scanned)
}

/// Books by what they share with the same one in another format.
struct Shelf {
    books: Vec<OnShelf>,
    by_key: HashMap<String, Vec<usize>>,
}

/// A book, and where its files are in each format it has.
pub struct OnShelf {
    pub id: String,
    pub details: Details,
    pub audio: Option<PathBuf>,
    pub text: Option<PathBuf>,
}

impl OnShelf {
    fn slot(&mut self, format: Format) -> &mut Option<PathBuf> {
        match format {
            Format::Audio => &mut self.audio,
            Format::Text => &mut self.text,
        }
    }
}

fn folder_key(path: &Path) -> String {
    format!("folder {}", path.display())
}

impl Shelf {
    fn new(books: Vec<OnShelf>) -> Shelf {
        let mut shelf = Shelf {
            books: Vec::new(),
            by_key: HashMap::new(),
        };
        for book in books {
            shelf.add(book);
        }
        shelf
    }

    fn add(&mut self, book: OnShelf) {
        let folders = [&book.audio, &book.text]
            .into_iter()
            .flatten()
            .map(|p| folder_key(p));
        for key in book.details.keys().into_iter().chain(folders) {
            self.by_key.entry(key).or_default().push(self.books.len());
        }
        self.books.push(book);
    }

    /// The book that lacks this format and is the same one: in the same folder,
    /// or by its details.
    fn take(&mut self, found: &Found, details: &Details) -> Option<String> {
        let free = |book: &mut OnShelf| book.slot(found.format).is_none();
        let folder = self
            .by_key
            .get(&folder_key(&found.path))
            .cloned()
            .unwrap_or_default();
        let folder = folder.into_iter().find(|i| free(&mut self.books[*i]));
        let like = || {
            let keys = details.keys();
            let mut all = keys
                .iter()
                .filter_map(|k| self.by_key.get(k))
                .flatten()
                .copied();
            all.find(|i| {
                let book = &mut self.books[*i];
                free(book) && book.details.same_book(details)
            })
        };
        let at = folder.or_else(like)?;
        *self.books[at].slot(found.format) = Some(found.path.clone());
        Some(self.books[at].id.clone())
    }
}

/// Brings the database in step with a library. `db` is locked only to write, so
/// the server keeps answering. Returns what couldn't be read.
pub fn run<D>(library: &str, root: &Path, db: impl Fn() -> D) -> Result<Vec<String>>
where
    D: std::ops::DerefMut<Target = Db>,
{
    let walk = walk(root)?;
    let known = db().known()?;
    let ours = |k: &&Known| k.library == library;
    if walk.found.is_empty() && known.iter().filter(ours).any(|k| !k.missing) {
        anyhow::bail!(
            "{} is empty: isn't it mounted? Its books are kept",
            root.display()
        );
    }
    let key = |path: &Path, format| (path.to_owned(), format);
    let by_path: HashMap<_, _> = known.iter().map(|k| (key(&k.path, k.format), k)).collect();
    let here: HashSet<_> = walk.found.iter().map(|f| key(&f.path, f.format)).collect();
    let mut shelf = Shelf::new(db().shelf()?);
    let mut moved: HashSet<i64> = HashSet::new();
    let mut problems = Vec::new();
    let (mut new, mut changed, mut gone) = (0, 0, 0);

    for found in &walk.found {
        let before = by_path.get(&key(&found.path, found.format));
        if let Some(before) = before
            && before.stamp == found.stamp
        {
            if before.missing {
                db().set_missing(before.id, false)?;
                changed += 1;
            }
            continue;
        }
        let read = || Ok((read(root, found)?, fingerprint(found)?));
        let (scanned, fingerprint) = match read() {
            Ok(read) => read,
            Err(e) => {
                let e: anyhow::Error = e;
                problems.push(format!("{}: {e:#}", found.path.display()));
                continue;
            }
        };
        let edition = crate::db::Edition {
            library: library.to_owned(),
            path: found.path.clone(),
            format: found.format,
            stamp: found.stamp.clone(),
            fingerprint,
        };
        // Somewhere else before, and not there any more.
        let from = || {
            known.iter().find(|k| {
                // Its folder can still be there, with other things in it.
                let left = if k.library == library {
                    !walk.unreadable.iter().any(|f| k.path.starts_with(f))
                } else {
                    !k.path.exists()
                };
                left && k.fingerprint == edition.fingerprint
                    && !here.contains(&key(&k.path, k.format))
                    && !moved.contains(&k.id)
            })
        };
        if let Some(id) = before.map(|b| b.id).or_else(|| from().map(|k| k.id)) {
            moved.insert(id);
            db().update_edition(id, &edition, &scanned)?;
            changed += 1;
            continue;
        }
        let book = shelf.take(found, &scanned.details);
        let id = db().add_edition(book.as_deref(), &edition, &scanned)?;
        if book.is_none() {
            let path = Some(found.path.clone());
            let (audio, text) = match found.format {
                Format::Audio => (path, None),
                Format::Text => (None, path),
            };
            shelf.add(OnShelf {
                id,
                details: scanned.details,
                audio,
                text,
            });
        }
        new += 1;
    }
    for known in known.iter().filter(ours) {
        let unread = walk.unreadable.iter().any(|f| known.path.starts_with(f));
        let found = here.contains(&key(&known.path, known.format));
        if !known.missing && !found && !unread && !moved.contains(&known.id) {
            db().set_missing(known.id, true)?;
            gone += 1;
        }
    }
    problems.extend(
        walk.unreadable
            .iter()
            .map(|f| format!("{}: can't be read", f.display())),
    );
    for problem in &problems {
        warn!("{problem}");
    }
    if new + changed + gone > 0 {
        info!("{library}: {new} new, {changed} changed, {gone} gone");
    }
    Ok(problems)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(root: &Path, files: &[&str]) {
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, file).unwrap();
        }
    }

    #[test]
    fn folders_become_books() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        touch(
            root,
            &[
                "Loose.m4b",
                "Loose.jpg",
                "Author/Discs/CD 1/01.mp3",
                "Author/Discs/CD 2/01.mp3",
                "Author/Discs/cover.jpg",
                "Author/Both/a.m4b",
                "Author/Both/a.pdf",
                "Author/Both/b.epub",
                "Ebooks/one.epub",
                "Ebooks/two.epub",
                "Ebooks/two.mobi",
                "Calibre/Title (1)/t.epub",
                "Calibre/Title (1)/metadata.opf",
                ".hidden/x.m4b",
                "notes.txt",
            ],
        );
        let mut found: Vec<_> = walk(root)
            .unwrap()
            .found
            .into_iter()
            .map(|f| {
                let path = f.path.strip_prefix(root).unwrap().display().to_string();
                (path, f.format, f.files.len(), f.extras.len())
            })
            .collect();
        found.sort_by(|a, b| (&a.0, a.1.name()).cmp(&(&b.0, b.1.name())));
        let found: Vec<_> = found
            .iter()
            .map(|f| (f.0.as_str(), f.1, f.2, f.3))
            .collect();
        assert_eq!(
            found,
            [
                ("Author/Both", Format::Audio, 1, 0),
                ("Author/Both", Format::Text, 2, 0),
                ("Author/Discs", Format::Audio, 2, 1),
                ("Calibre/Title (1)", Format::Text, 1, 1),
                ("Ebooks/one.epub", Format::Text, 1, 0),
                ("Ebooks/two.epub", Format::Text, 2, 0),
                ("Loose.m4b", Format::Audio, 1, 1),
            ]
        );
    }

    #[test]
    fn a_library_that_isnt_there_is_an_error() {
        assert!(walk(Path::new("/nonexistent/library")).is_err());
    }
}
