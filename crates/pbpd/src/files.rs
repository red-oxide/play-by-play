// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Opens, moves and makes files without being led astray.
//!
//! Others can often write to a library: a media group, or another server. They
//! could put a link where a file was, to have `pbp`, which is root, move books over
//! the system's files, or the server send its own database. So nothing here follows
//! a link, and nothing that changes files leaves the library.

use std::{
    ffi::OsStr,
    fs::{self, File, Permissions},
    io::{Error, ErrorKind, Read, Result, Write},
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Component, Path, PathBuf},
};

use rustix::{
    fs::{
        AtFlags, Mode, OFlags, RawMode, RenameFlags, mkdirat, openat, renameat, renameat_with,
        statat, unlinkat,
    },
    io::Errno,
};

/// Opens a regular file to read: not a link, and nothing that could block, such as
/// a pipe.
pub fn open(path: &Path) -> Result<File> {
    let flags = OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(i32::try_from(flags.bits()).unwrap_or_default())
        .open(path)?;
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(Error::new(
            ErrorKind::InvalidInput,
            "it isn't a regular file",
        ))
    }
}

/// Reads a file of at most this size.
pub fn read(path: &Path, most: u64) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    open(path)?.take(most + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > most {
        return Err(Error::new(ErrorKind::FileTooLarge, "it's too large"));
    }
    Ok(bytes)
}

/// Whether a file is in a folder once every link on the way is followed.
pub fn is_inside(path: &Path, root: &Path) -> bool {
    let real = |p: &Path| p.canonicalize().ok();
    real(path)
        .zip(real(root))
        .is_some_and(|(path, root)| path.starts_with(root))
}

/// A library to change files in. Every path given is one in it, and every folder on
/// the way is opened from the one it's in.
pub struct Library {
    root: OwnedFd,
    path: PathBuf,
}

fn folder(at: impl AsFd, name: &OsStr) -> std::result::Result<OwnedFd, Errno> {
    let flags = OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    openat(at, name, flags, Mode::empty())
}

impl Library {
    /// The library itself can be behind a link: whoever set it up chose that.
    pub fn open(path: &Path) -> Result<Library> {
        let root = File::open(path)?;
        if !root.metadata()?.is_dir() {
            return Err(Error::new(
                ErrorKind::NotADirectory,
                "the library isn't a folder",
            ));
        }
        Ok(Library {
            root: root.into(),
            path: path.to_owned(),
        })
    }

    pub fn has(&self, path: &Path) -> bool {
        path != self.path && path.starts_with(&self.path)
    }

    /// The folder a path is in, and its name there. Makes folders that are missing if
    /// asked to, each like the one it's in.
    fn parent<'a>(&self, path: &'a Path, make: bool) -> Result<(OwnedFd, &'a OsStr)> {
        let outside = || Error::new(ErrorKind::PermissionDenied, "it's outside the library");
        let inside = path.strip_prefix(&self.path).map_err(|_| outside())?;
        let mut names = Vec::new();
        for part in inside.components() {
            match part {
                Component::Normal(name) => names.push(name),
                _ => return Err(outside()),
            }
        }
        let name = names.pop().ok_or_else(outside)?;
        let mut at = self.root.try_clone()?;
        for part in names {
            at = match folder(&at, part) {
                Err(Errno::NOENT) if make => make_folder(&at, part)?,
                Err(Errno::LOOP | Errno::NOTDIR) => {
                    let problem = format!("{} isn't a folder", part.display());
                    return Err(Error::new(ErrorKind::NotADirectory, problem));
                }
                found => found?,
            };
        }
        Ok((at, name))
    }

    /// Whether anything is there, a link included.
    pub fn exists(&self, path: &Path) -> Result<bool> {
        match self.parent(path, false) {
            Ok((at, name)) => is_there(&at, name),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Moves a file here, from this library or another. Never replaces one.
    pub fn take(&self, from: &Library, source: &Path, to: &Path) -> Result<()> {
        let (source, source_name) = from.parent(source, false)?;
        let (target, name) = self.parent(to, true)?;
        match renameat_with(&source, source_name, &target, name, RenameFlags::NOREPLACE) {
            // Some file systems can't promise that, so this is the next best.
            Err(Errno::INVAL | Errno::NOSYS | Errno::OPNOTSUPP) => {
                if is_there(&target, name)? {
                    return Err(ErrorKind::AlreadyExists.into());
                }
                renameat(&source, source_name, &target, name)?;
            }
            done => done?,
        }
        Ok(())
    }

    /// Writes a new file, owned like the folder it's in.
    pub fn write_new(&self, path: &Path, text: &str) -> Result<()> {
        let (at, name) = self.parent(path, true)?;
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(openat(&at, name, flags, Mode::from_raw_mode(0o644))?);
        file.write_all(text.as_bytes())?;
        let like = File::from(at).metadata()?;
        own_like(&file, &like)?;
        file.set_permissions(Permissions::from_mode(like.mode() & 0o666))
    }

    /// Deletes a file if this is still all that's in it. Whether it did.
    pub fn delete_same(&self, path: &Path, text: &str) -> Result<bool> {
        let (at, name) = self.parent(path, false)?;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let mut now = Vec::new();
        let most = text.len() as u64 + 1;
        File::from(openat(&at, name, flags, Mode::empty())?)
            .take(most)
            .read_to_end(&mut now)?;
        if now != text.as_bytes() {
            return Ok(false);
        }
        unlinkat(&at, name, AtFlags::empty())?;
        Ok(true)
    }

    /// Removes the folder a path was in, and those above it, as long as they're
    /// empty.
    pub fn tidy(&self, path: &Path) {
        let mut folder = path.parent();
        while let Some(path) = folder.filter(|f| self.has(f)) {
            // Fails when there's anything left in it, which is the point.
            let removed = self
                .parent(path, false)
                .and_then(|(at, name)| Ok(unlinkat(&at, name, AtFlags::REMOVEDIR)?));
            if removed.is_err() {
                break;
            }
            folder = path.parent();
        }
    }
}

fn is_there(at: &OwnedFd, name: &OsStr) -> Result<bool> {
    match statat(at, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(_) => Ok(true),
        Err(Errno::NOENT) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn own_like(file: &File, like: &fs::Metadata) -> Result<()> {
    // Only root can give files away. Everyone else's are their own, and a folder with the
    // setgid bit passes its group on by itself. The server may not even try: its sandbox
    // ends it for that.
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let now = file.metadata()?;
    if (now.uid(), now.gid()) != (like.uid(), like.gid()) {
        std::os::unix::fs::fchown(file, Some(like.uid()), Some(like.gid()))?;
    }
    Ok(())
}

fn make_folder(at: &OwnedFd, name: &OsStr) -> std::result::Result<OwnedFd, Errno> {
    let errno = |e: Error| Errno::from_io_error(&e).unwrap_or(Errno::IO);
    let like = File::from(at.try_clone().map_err(errno)?)
        .metadata()
        .map_err(errno)?;
    // The system's own type for it is smaller on a Mac, where the apps' tests build this.
    let mode = Mode::from_raw_mode((like.mode() & 0o777) as RawMode);
    match mkdirat(at, name, mode) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(e),
    }
    let new = folder(at, name)?;
    let made = File::from(new.try_clone().map_err(errno)?);
    own_like(&made, &like).map_err(errno)?;
    // The sandboxed server may not set the setgid bit, but there the folder gets it
    // from the one it's in.
    if made.metadata().map_err(errno)?.mode() & 0o7777 != like.mode() & 0o7777 {
        let _ = made.set_permissions(Permissions::from_mode(like.mode() & 0o7777));
    }
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn library() -> (tempfile::TempDir, Library, PathBuf) {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().join("library");
        fs::create_dir(&root).unwrap();
        fs::create_dir(folder.path().join("outside")).unwrap();
        fs::write(folder.path().join("outside/secret"), "secret").unwrap();
        let library = Library::open(&root).unwrap();
        (folder, library, root)
    }

    #[test]
    fn links_arent_followed() {
        let (folder, library, root) = library();
        let outside = folder.path().join("outside");
        symlink(&outside, root.join("Dracula")).unwrap();
        symlink(outside.join("secret"), root.join("a.epub")).unwrap();
        fs::write(root.join("b.epub"), "b").unwrap();

        assert!(open(&root.join("a.epub")).is_err());
        assert!(!is_inside(&root.join("a.epub"), &root));
        assert!(is_inside(&root.join("b.epub"), &root));
        let into = root.join("Dracula/b.epub");
        assert!(library.take(&library, &root.join("b.epub"), &into).is_err());
        assert!(library.write_new(&root.join("Dracula/new/x"), "x").is_err());
        assert!(library.write_new(&root.join("a.epub"), "x").is_err());
        assert!(
            library
                .delete_same(&root.join("Dracula/secret"), "secret")
                .is_err()
        );
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        // A link itself can be moved, as it's only that.
        library
            .take(&library, &root.join("a.epub"), &root.join("c/a.epub"))
            .unwrap();
        assert!(root.join("c/a.epub").is_symlink());
    }

    #[test]
    fn paths_stay_in_the_library() {
        let (folder, library, root) = library();
        fs::write(root.join("b"), "b").unwrap();
        for bad in [
            folder.path().join("outside/new"),
            root.join("../outside/new"),
            root.join("x/../../outside/new"),
            root.clone(),
        ] {
            assert!(
                library.take(&library, &root.join("b"), &bad).is_err(),
                "{bad:?}"
            );
            assert!(library.write_new(&bad, "x").is_err(), "{bad:?}");
        }
    }

    #[test]
    fn nothing_is_replaced() {
        let (_folder, library, root) = library();
        fs::write(root.join("a"), "a").unwrap();
        fs::write(root.join("b"), "b").unwrap();
        assert!(
            library
                .take(&library, &root.join("a"), &root.join("b"))
                .is_err()
        );
        assert!(library.write_new(&root.join("b"), "x").is_err());
        assert_eq!(fs::read_to_string(root.join("b")).unwrap(), "b");
        assert!(!library.delete_same(&root.join("b"), "other").unwrap());
        assert!(library.delete_same(&root.join("b"), "b").unwrap());
        assert!(!library.exists(&root.join("b")).unwrap());
        assert!(!library.exists(&root.join("none/b")).unwrap());
    }

    #[test]
    fn folders_are_made_like_theirs_and_tidied() {
        let (_folder, library, root) = library();
        fs::set_permissions(&root, Permissions::from_mode(0o750)).unwrap();
        library.write_new(&root.join("a/b/c"), "x").unwrap();
        let mode = |path: &str| fs::metadata(root.join(path)).unwrap().mode() & 0o7777;
        assert_eq!(
            (mode("a"), mode("a/b"), mode("a/b/c")),
            (0o750, 0o750, 0o640)
        );
        library.delete_same(&root.join("a/b/c"), "x").unwrap();
        library.tidy(&root.join("a/b/c"));
        assert!(!root.join("a").exists() && root.exists());
    }

    #[test]
    fn only_regular_files_of_a_size_are_read() {
        let (folder, _, root) = library();
        assert!(open(folder.path()).is_err());
        assert!(open(Path::new("/dev/zero")).is_err());
        fs::write(root.join("a"), "12345").unwrap();
        assert_eq!(read(&root.join("a"), 5).unwrap(), b"12345");
        assert!(read(&root.join("a"), 4).is_err());
    }
}
