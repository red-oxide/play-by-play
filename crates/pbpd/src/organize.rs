// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Puts a library in order: one folder for each book, with its audio and its
//! text together, and one for each series.
//!
//! ```text
//! Dracula/Dracula.m4b
//! Dracula/Dracula.epub
//! Discworld/05 - Sourcery/Sourcery.epub
//! ```
//!
//! Authors are only in the name when books share a title, as in `Persuasion
//! (Jane Austen)`. What a book's old folders said, and its files don't, is kept
//! in a `metadata.json` next to it.
//!
//! `pbp organize` does this, not the server, which only ever reads
//! the library. Files are renamed, never copied or overwritten, and the next
//! scan knows them by their contents, so nobody loses their place.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::{
    audio,
    db::OnDisk,
    details::Edits,
    files::Library,
    model::{Details, Format, Series},
};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Move { from: PathBuf, to: PathBuf },
    Write { path: PathBuf, text: String },
}

#[derive(Debug, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Books left where they are, and why.
    pub skipped: Vec<(PathBuf, String)>,
    /// Books that are in place already.
    pub in_place: usize,
}

/// A name that any file system and share takes, and that scans don't skip.
pub fn safe(name: &str) -> String {
    let mut safe = String::new();
    for c in name.replace(": ", " - ").chars() {
        safe.push(match c {
            '/' | '\\' | ':' | '|' => '-',
            '"' => '\'',
            '<' | '>' | '?' | '*' => continue,
            c if c.is_control() => ' ',
            c => c,
        });
    }
    let safe = safe.split_whitespace().collect::<Vec<_>>().join(" ");
    // Windows drops dots at the end, and hidden names are skipped.
    let mut safe = safe
        .trim_start_matches(['.', '@', '#', ' '])
        .trim_end_matches(['.', ' ']);
    while safe.len() > 150 {
        safe = &safe[..safe.floor_char_boundary(safe.len() - 1)];
    }
    // Cutting it can leave one at the end again.
    safe.trim_end_matches(['.', ' ']).to_owned()
}

/// "5" is "05", to sort by; "1.5" is "01.5".
fn padded(number: &str) -> String {
    let digits = number.chars().take_while(char::is_ascii_digit).count();
    format!("{}{number}", if digits == 1 { "0" } else { "" })
}

/// The folder of a book's series, if it has one, the start of its own folder's
/// name, and its title.
pub fn names(details: &Details) -> Option<(PathBuf, String, String)> {
    let title = safe(&details.title);
    if title.is_empty() {
        return None;
    }
    let mut series_folder = PathBuf::new();
    let mut prefix = String::new();
    let series = details.series.first();
    if let Some((name, number)) = series.map(|s| (safe(&s.name), &s.number))
        && !name.is_empty()
    {
        series_folder.push(name);
        if let Some(number) = number.as_deref().map(safe).filter(|n| !n.is_empty()) {
            prefix = format!("{} - ", padded(&number));
        }
    }
    Some((series_folder, prefix, title))
}

/// The first of some people, for a folder's name.
pub(crate) fn person(list: &[String]) -> Option<String> {
    list.first().map(|p| safe(p)).filter(|p| !p.is_empty())
}

fn lower(path: &Path) -> String {
    // Some shares don't tell case apart.
    path.to_string_lossy().to_lowercase()
}

/// The folder for each book in its library, by id. Books that would share one
/// get the author's name too, and then the reader's; what still clashes is left
/// out. None of them gets the plain name then, so adding a book doesn't change
/// which one does.
fn folders(books: &[&OnDisk]) -> HashMap<String, (PathBuf, String)> {
    let mut found: HashMap<String, (PathBuf, String)> = HashMap::new();
    let mut left: Vec<&&OnDisk> = books.iter().collect();
    for more in 0..3 {
        let mut by_folder: BTreeMap<String, Vec<(&&OnDisk, PathBuf, String)>> = BTreeMap::new();
        for book in left {
            let Some((series, prefix, title)) = names(&book.details) else {
                continue;
            };
            let mut name = format!("{prefix}{title}");
            if let Some(author) = person(&book.details.authors).filter(|_| more >= 1) {
                name = format!("{name} ({author})");
            }
            if let Some(narrator) = person(&book.details.narrators).filter(|_| more >= 2) {
                name = format!("{name} {{{narrator}}}");
            }
            let folder = series.join(name);
            by_folder
                .entry(lower(&folder))
                .or_default()
                .push((book, folder, title));
        }
        left = Vec::new();
        for (_, sharing) in by_folder {
            let ids: HashSet<&str> = sharing.iter().map(|(b, ..)| b.book.as_str()).collect();
            if ids.len() > 1 {
                left.extend(sharing.into_iter().map(|(b, ..)| b));
            } else if let Some((book, folder, title)) = sharing.into_iter().next() {
                found.insert(book.book.clone(), (folder, title));
            }
        }
    }
    found
}

/// Everything in a book's folder that goes with it: not the folders of other
/// books.
fn files_in(folder: &Path, discs: &HashSet<PathBuf>) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            files.push(entry.path());
        } else if discs.contains(&entry.path()) {
            files.extend(files_in(&entry.path(), discs)?);
        }
    }
    files.sort();
    Ok(files)
}

pub(crate) fn book_format(path: &Path) -> Option<Format> {
    if audio::mime(path).is_some() {
        Some(Format::Audio)
    } else if crate::scan::TEXT_TYPES.contains(&audio::extension(path).as_str()) {
        Some(Format::Text)
    } else {
        None
    }
}

/// What only a book's old folders said, as Audiobookshelf's `metadata.json`.
fn sidecar(said: &Edits) -> String {
    let mut file = Map::new();
    for (key, value) in said {
        match key.as_str() {
            "year" => file.insert("publishedYear".into(), json!(value.to_string())),
            "series" => {
                let series: Vec<Series> = serde_json::from_value(value.clone()).unwrap_or_default();
                let written = series.into_iter().map(|s| match s.number {
                    Some(number) => format!("{} #{number}", s.name),
                    None => s.name,
                });
                file.insert(key.clone(), written.collect::<Value>())
            }
            _ => file.insert(key.clone(), value.clone()),
        };
    }
    format!("{:#}\n", Value::Object(file))
}

/// Works out what to move. `into` puts every book in one library; otherwise each
/// stays in its own.
pub fn plan(
    books: &[OnDisk],
    libraries: &BTreeMap<String, PathBuf>,
    into: Option<&str>,
) -> Result<Plan> {
    let mut plan = Plan::default();
    let library_of = |book: &OnDisk| into.unwrap_or(&book.library).to_owned();
    let mut targets = HashMap::new();
    for (name, root) in libraries {
        let here: Vec<&OnDisk> = books.iter().filter(|b| library_of(b) == *name).collect();
        for (book, (folder, title)) in folders(&here) {
            targets.insert((name.clone(), book), (root.join(folder), title));
        }
    }
    // Folders shared by both formats are moved once, as one. Audio goes first,
    // so the text joins it.
    let mut groups: BTreeMap<&Path, Vec<&OnDisk>> = BTreeMap::new();
    for book in books {
        groups.entry(&book.path).or_default().push(book);
    }
    let mut groups: Vec<(&Path, Vec<&OnDisk>)> = groups.into_iter().collect();
    groups.sort_by_key(|(_, all)| all.iter().all(|b| b.format == Format::Text));

    let mut taken: HashSet<String> = HashSet::new();
    for (path, all) in groups {
        match move_book(path, &all, &targets, &library_of(all[0]), &mut taken) {
            Ok(steps) if steps.is_empty() => plan.in_place += 1,
            Ok(steps) => plan.steps.extend(steps),
            Err(e) => plan.skipped.push((path.to_owned(), format!("{e:#}"))),
        }
    }
    Ok(plan)
}

/// The steps for the files at one path. Fails when they have to stay.
fn move_book(
    path: &Path,
    all: &[&OnDisk],
    targets: &HashMap<(String, String), (PathBuf, String)>,
    library: &str,
    taken: &mut HashSet<String>,
) -> Result<Vec<Step>> {
    if all.iter().any(|b| b.book != all[0].book) {
        bail!("its audio and its text are different books: merge them first");
    }
    let key = (library.to_owned(), all[0].book.clone());
    let (target, title) = targets
        .get(&key)
        .context("it has no title, or another book has the same title, author and narrator")?;

    let is_file = all.iter().any(|b| b.files.iter().any(|f| f == path));
    let (from, files) = if is_file {
        // With what's named like it, such as its cover or another type.
        let folder = path.parent().context("it's in no folder")?;
        let mut files = files_in(folder, &HashSet::new())?;
        files.retain(|f| f.file_stem() == path.file_stem());
        (folder, files)
    } else {
        let parents = all.iter().flat_map(|b| &b.files).filter_map(|f| f.parent());
        let discs = parents.filter(|p| *p != path).map(Path::to_owned).collect();
        (path, files_in(path, &discs)?)
    };

    let audio = files
        .iter()
        .filter(|f| book_format(f) == Some(Format::Audio))
        .count();
    let texts: Vec<String> = files
        .iter()
        .filter(|f| book_format(f) == Some(Format::Text))
        .map(|f| audio::extension(f))
        .collect();
    // One of each type at most, or they'd get the same name.
    let one_text = texts.iter().collect::<HashSet<_>>().len() == texts.len();

    let ours: HashSet<&PathBuf> = files.iter().collect();
    let mut steps = Vec::new();
    let mut names: HashSet<String> = HashSet::new();
    for file in &files {
        let renamed = match book_format(file) {
            // The parts of a longer audiobook keep their names, which order them.
            Some(Format::Audio) => audio == 1,
            Some(Format::Text) => one_text,
            None => false,
        };
        let mut to = if renamed {
            target.join(format!("{title}.{}", audio::extension(file)))
        } else {
            target.join(file.strip_prefix(from)?)
        };
        let free = |to: &Path, names: &HashSet<String>| {
            let name = lower(to);
            !(to.symlink_metadata().is_ok() && !ours.contains(&to.to_owned()))
                && !taken.contains(&name)
                && !names.contains(&name)
        };
        // A second cover.jpg is kept beside the first; a second book isn't.
        if !free(&to, &names) && book_format(file).is_none() {
            let stem = to
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let extension = to.extension().map(|e| format!(".{}", e.to_string_lossy()));
            let extension = extension.unwrap_or_default();
            let mut others =
                (2..100).map(|n| to.with_file_name(format!("{stem} ({n}){extension}")));
            to = others.find(|t| free(t, &names)).unwrap_or(to);
        }
        if !free(&to, &names) {
            bail!("{} is there already", to.display());
        }
        names.insert(lower(&to));
        if *file != to {
            steps.push(Step::Move {
                from: file.clone(),
                to,
            });
        }
    }

    // Left to right: what the audio's folders said comes first.
    let mut said = Edits::new();
    for (key, value) in all.iter().flat_map(|b| &b.from_folders) {
        said.entry(key.clone()).or_insert_with(|| value.clone());
    }
    if !steps.is_empty() && !said.is_empty() {
        let path = target.join("metadata.json");
        if names.contains(&lower(&path)) || path.exists() {
            let missing: Vec<&str> = said.keys().map(String::as_str).collect();
            bail!(
                "only its folders say its {}: add that to its metadata.json first",
                missing.join(", ")
            );
        }
        // The text joining it later brings a file of its own only if this doesn't
        // say as much.
        if taken.insert(lower(&path)) {
            steps.push(Step::Write {
                path,
                text: sidecar(&said),
            });
        }
    }
    taken.extend(names);
    Ok(steps)
}

/// The library a path is in.
fn library<'a>(libraries: &'a [Library], path: &Path) -> Result<&'a Library> {
    let found = libraries.iter().find(|l| l.has(path));
    found.with_context(|| format!("{} isn't in a library", path.display()))
}

fn open_all(roots: &[PathBuf]) -> Result<Vec<Library>> {
    let open =
        |root: &PathBuf| Library::open(root).with_context(|| format!("opening {}", root.display()));
    roots.iter().map(open).collect()
}

/// Takes the steps, writing each to `log` before it's taken, and removes folders
/// this leaves empty. Stops at the first problem; the log says how far it got.
pub fn apply(steps: &[Step], roots: &[PathBuf], log: &mut impl Write) -> Result<()> {
    let libraries = open_all(roots)?;
    // A file may go where another one is now: first out of the way, then in.
    let (mut first, mut last) = (Vec::new(), Vec::new());
    for (n, step) in steps.iter().enumerate() {
        match step {
            Step::Move { from, to } if library(&libraries, to)?.exists(to)? => {
                let aside = from.with_file_name(format!(".play-by-play-{n}"));
                first.push(Step::Move {
                    from: from.clone(),
                    to: aside.clone(),
                });
                last.push(Step::Move {
                    from: aside,
                    to: to.clone(),
                });
            }
            Step::Move { .. } => first.push(step.clone()),
            Step::Write { .. } => last.push(step.clone()),
        }
    }
    first.extend(last);
    for step in &first {
        let (Step::Move { to, .. } | Step::Write { path: to, .. }) = step;
        let target = library(&libraries, to)?;
        if target.exists(to)? {
            bail!("{} is there already", to.display());
        }
        serde_json::to_writer(&mut *log, step)?;
        writeln!(log)?;
        log.flush()?;
        match step {
            Step::Write { text, .. } => target
                .write_new(to, text)
                .with_context(|| format!("writing {}", to.display()))?,
            Step::Move { from, .. } => match target.take(library(&libraries, from)?, from, to) {
                Err(e) if e.kind() == ErrorKind::CrossesDevices => bail!(
                    "{} is on another file system than {}, so it can't be renamed there. \
                     Organize each library on its own, or move the files yourself",
                    to.display(),
                    from.display()
                ),
                done => done.with_context(|| format!("moving {}", from.display()))?,
            },
        }
    }
    for step in &first {
        if let Step::Move { from, .. } = step {
            library(&libraries, from)?.tidy(from);
        }
    }
    Ok(())
}

/// Takes back the steps in a log, the last one first. Returns how many files it
/// moved back, and what it had to leave.
pub fn undo(log: &str, roots: &[PathBuf]) -> Result<(usize, Vec<PathBuf>)> {
    let libraries = open_all(roots)?;
    let (mut moved, mut left) = (0, Vec::new());
    let steps: Vec<Step> = log
        .lines()
        .map(|line| serde_json::from_str(line).context("that isn't a log of moves"))
        .collect::<Result<_>>()?;
    for step in steps.into_iter().rev() {
        match step {
            // Left alone once someone changed it.
            Step::Write { path, text } => {
                let library = library(&libraries, &path)?;
                if library.exists(&path)? && library.delete_same(&path, &text)? {
                    library.tidy(&path);
                }
            }
            Step::Move { from, to } => {
                let (source, target) = (library(&libraries, &to)?, library(&libraries, &from)?);
                if !source.exists(&to)? {
                    // The last one in the log may not have happened.
                    continue;
                }
                if target.exists(&from)? {
                    left.push(to);
                    continue;
                }
                target
                    .take(source, &to, &from)
                    .with_context(|| format!("moving {}", to.display()))?;
                source.tidy(&to);
                moved += 1;
            }
        }
    }
    Ok((moved, left))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Shelf {
        root: tempfile::TempDir,
        books: Vec<OnDisk>,
    }

    impl Shelf {
        fn new() -> Shelf {
            Shelf {
                root: tempfile::tempdir().unwrap(),
                books: Vec::new(),
            }
        }

        fn path(&self, path: &str) -> PathBuf {
            self.root.path().join(path)
        }

        fn roots(&self) -> [PathBuf; 1] {
            [self.root.path().to_owned()]
        }

        fn touch(&self, files: &[&str]) {
            for file in files {
                let path = self.path(file);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, file).unwrap();
            }
        }

        /// Adds a book by its files, the first path being where it is.
        fn add(&mut self, id: &str, details: Details, format: Format, path: &str, files: &[&str]) {
            self.touch(files);
            self.books.push(OnDisk {
                book: id.into(),
                details,
                from_folders: Edits::new(),
                library: "books".into(),
                path: self.path(path),
                format,
                files: files.iter().map(|f| self.path(f)).collect(),
            });
        }

        fn plan(&self) -> Plan {
            let libraries = [("books".to_owned(), self.root.path().to_owned())].into();
            plan(&self.books, &libraries, None).unwrap()
        }

        fn files(&self) -> Vec<String> {
            fn walk(path: &Path, root: &Path, files: &mut Vec<String>) {
                for entry in fs::read_dir(path).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        let before = files.len();
                        walk(&path, root, files);
                        if files.len() == before {
                            files.push(format!("{} (empty)", path.display()));
                        }
                    } else {
                        files.push(path.strip_prefix(root).unwrap().display().to_string());
                    }
                }
            }
            let mut files = Vec::new();
            walk(self.root.path(), self.root.path(), &mut files);
            files.sort();
            files
        }
    }

    fn book(author: &str, title: &str) -> Details {
        Details {
            title: title.into(),
            authors: vec![author.into()],
            ..Details::default()
        }
    }

    fn in_series(mut details: Details, name: &str, number: &str) -> Details {
        details.series = vec![Series {
            name: name.into(),
            number: Some(number.into()),
        }];
        details
    }

    #[test]
    fn names_are_safe_and_read_back_the_same() {
        let details = in_series(book("A", "What? A \"Book\": 1/2"), "Some: Series", "1.5");
        let (series, prefix, title) = names(&details).unwrap();
        assert_eq!(title, "What A 'Book' - 1-2");
        assert_eq!(prefix, "01.5 - ");
        let read = crate::details::from_path(&series.join(format!("{prefix}{title}")), false);
        assert_eq!(
            read.series[0],
            Series {
                name: "Some - Series".into(),
                number: Some("1.5".into())
            }
        );
        assert_eq!(read.title, title);
        assert!(read.authors.is_empty());
        assert!(names(&book("x", "...")).is_none());
        assert!(safe(&"é".repeat(200)).len() <= 150);
        assert_eq!(safe(".hack//"), "hack--");
        assert_eq!(safe(&format!("{}. b", "a".repeat(149))), "a".repeat(149));
    }

    #[test]
    fn both_formats_end_up_in_one_folder_and_back() {
        let mut library = Shelf::new();
        let dracula = book("Bram Stoker", "Dracula");
        library.add(
            "1",
            dracula.clone(),
            Format::Audio,
            "Bram Stoker/drac",
            &["Bram Stoker/drac/d.m4b"],
        );
        library.books[0].from_folders = json!({"authors": ["Bram Stoker", "Jane Doe"]})
            .as_object()
            .unwrap()
            .clone();
        library.touch(&["Bram Stoker/drac/cover.jpg", "Bram Stoker/drac/notes.txt"]);
        library.add(
            "1",
            dracula,
            Format::Text,
            "ebooks/Dracula.epub",
            &["ebooks/Dracula.epub"],
        );
        library.touch(&["ebooks/Dracula.jpg", "ebooks/Other.txt"]);
        let long = in_series(book("A Writer", "Long"), "Saga", "2");
        library.add(
            "2",
            long,
            Format::Audio,
            "long",
            &["long/CD 1/1.mp3", "long/CD 2/1.mp3"],
        );
        library.touch(&["long/extra/keep.txt"]);
        let before = library.files();
        let plan = library.plan();
        assert!(plan.skipped.is_empty(), "{:?}", plan.skipped);

        let mut log = Vec::new();
        apply(&plan.steps, &library.roots(), &mut log).unwrap();
        assert_eq!(
            library.files(),
            [
                "Dracula/Dracula.epub",
                "Dracula/Dracula.jpg",
                "Dracula/Dracula.m4b",
                "Dracula/cover.jpg",
                "Dracula/metadata.json",
                "Dracula/notes.txt",
                "Saga/02 - Long/CD 1/1.mp3",
                "Saga/02 - Long/CD 2/1.mp3",
                "ebooks/Other.txt",
                "long/extra/keep.txt",
            ]
        );
        let said = fs::read_to_string(library.path("Dracula/metadata.json")).unwrap();
        let said = crate::details::from_json(&said).unwrap();
        assert_eq!(said.authors, ["Bram Stoker", "Jane Doe"]);

        let (_, left) = undo(&String::from_utf8(log).unwrap(), &library.roots()).unwrap();
        assert!(left.is_empty());
        assert_eq!(library.files(), before);
    }

    #[test]
    fn a_library_in_order_stays_as_it_is() {
        let mut library = Shelf::new();
        library.add(
            "1",
            book("Jane Austen", "Emma"),
            Format::Audio,
            "Emma",
            &["Emma/Emma.m4b"],
        );
        library.add(
            "1",
            book("Jane Austen", "Emma"),
            Format::Text,
            "Emma",
            &["Emma/Emma.epub"],
        );
        library.touch(&["Emma/cover.jpg"]);
        // A series called like a book, and in the same folder.
        let sequel = in_series(book("Jane Austen", "Emma Two"), "Emma", "2");
        library.add(
            "2",
            sequel,
            Format::Text,
            "Emma/02 - Emma Two",
            &["Emma/02 - Emma Two/Emma Two.epub"],
        );
        let plan = library.plan();
        assert_eq!(
            (plan.steps, plan.skipped.len(), plan.in_place),
            (vec![], 0, 2)
        );
    }

    #[test]
    fn authors_and_narrators_tell_books_apart() {
        let mut library = Shelf::new();
        let read_by = |details: Details, name: &str| Details {
            narrators: vec![name.into()],
            ..details
        };
        library.add(
            "1",
            read_by(book("Jane Austen", "Persuasion"), "One"),
            Format::Audio,
            "a",
            &["a/x.m4b"],
        );
        library.add(
            "2",
            read_by(book("Jane Austen", "persuasion"), "Two"),
            Format::Audio,
            "b",
            &["b/x.m4b"],
        );
        library.add(
            "3",
            book("Someone Else", "Persuasion"),
            Format::Text,
            "c.epub",
            &["c.epub"],
        );
        library.add("4", book("Twin", "Same"), Format::Audio, "d", &["d/x.m4b"]);
        library.add("5", book("Twin", "Same"), Format::Audio, "e", &["e/x.m4b"]);
        let plan = library.plan();
        assert_eq!(plan.skipped.len(), 2, "{:?}", plan.skipped);
        apply(&plan.steps, &library.roots(), &mut Vec::new()).unwrap();
        assert_eq!(
            library.files(),
            [
                "Persuasion (Jane Austen) {One}/Persuasion.m4b",
                "Persuasion (Someone Else)/Persuasion.epub",
                "d/x.m4b",
                "e/x.m4b",
                "persuasion (Jane Austen) {Two}/persuasion.m4b",
            ]
        );
    }

    #[test]
    fn nothing_is_overwritten() {
        let mut library = Shelf::new();
        library.add(
            "1",
            book("Jane Austen", "Emma"),
            Format::Audio,
            "emma.m4b",
            &["emma.m4b"],
        );
        // Not one the server knows.
        library.touch(&["Emma/Emma.m4b"]);
        let plan = library.plan();
        assert!(plan.steps.is_empty());
        assert!(plan.skipped[0].1.contains("is there already"));
    }

    /// `pbp` is root, and others can often write to a library.
    #[test]
    fn a_link_in_the_library_leads_nowhere() {
        let mut library = Shelf::new();
        let outside = tempfile::tempdir().unwrap();
        let dracula = book("Bram Stoker", "Dracula");
        library.add("1", dracula, Format::Audio, "a.m4b", &["a.m4b"]);
        std::os::unix::fs::symlink(outside.path(), library.path("Dracula")).unwrap();
        let plan = library.plan();
        assert!(apply(&plan.steps, &library.roots(), &mut Vec::new()).is_err());
        let log = json!({"write": {"path": "/etc/passwd", "text": "x"}}).to_string();
        assert!(undo(&log, &library.roots()).is_err());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
        assert!(library.path("a.m4b").exists());
    }

    #[test]
    fn files_can_trade_places_and_back() {
        let mut library = Shelf::new();
        library.add(
            "1",
            book("A", "Two"),
            Format::Audio,
            "One",
            &["One/One.m4b"],
        );
        library.add(
            "2",
            book("A", "One"),
            Format::Audio,
            "Two",
            &["Two/Two.m4b"],
        );
        // One's own file is in the way of the other's, by another name.
        fs::rename(library.path("One/One.m4b"), library.path("One/Two.m4b")).unwrap();
        fs::rename(library.path("Two/Two.m4b"), library.path("Two/One.m4b")).unwrap();
        library.books[0].files = vec![library.path("One/Two.m4b")];
        library.books[1].files = vec![library.path("Two/One.m4b")];
        let plan = library.plan();
        let mut log = Vec::new();
        apply(&plan.steps, &library.roots(), &mut log).unwrap();
        assert_eq!(library.files(), ["One/One.m4b", "Two/Two.m4b"]);
        assert_eq!(
            fs::read_to_string(library.path("Two/Two.m4b")).unwrap(),
            "One/One.m4b"
        );
        undo(&String::from_utf8(log).unwrap(), &library.roots()).unwrap();
        assert_eq!(library.files(), ["One/Two.m4b", "Two/One.m4b"]);
    }
}
