// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Finds, checks and resizes covers.

use std::{
    collections::HashSet,
    fs,
    io::Cursor,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use sha2::{Digest, Sha256};

use crate::{audio, db::CoverAt, epub, files, lookup::LARGEST_COVER, scan::hex};

/// The widths covers are resized to. Others get the next larger one.
pub const WIDTHS: [u32; 3] = [200, 400, 800];

pub struct Covers {
    /// Those that were set.
    set: PathBuf,
    /// Resized ones, which can be deleted at any time.
    cache: PathBuf,
}

pub struct Image {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
}

/// How long a resized cover is kept. Making it again is quick.
const KEPT: Duration = Duration::from_secs(60 * 24 * 60 * 60);

fn kind(bytes: &[u8]) -> Result<ImageFormat> {
    match image::guess_format(bytes)? {
        kind @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP) => Ok(kind),
        _ => bail!("covers have to be JPEG, PNG or WebP"),
    }
}

/// Reads an image, of whatever size it can be without using up the memory.
pub fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), kind(bytes)?);
    // A small file can claim to be huge.
    let mut limits = Limits::default();
    limits.max_image_width = Some(8_000);
    limits.max_image_height = Some(8_000);
    limits.max_alloc = Some(200 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader.decode()?)
}

impl Covers {
    pub fn new(state: &Path, cache: &Path) -> Result<Covers> {
        let covers = Covers {
            set: state.join("covers"),
            cache: cache.to_owned(),
        };
        for folder in [&covers.set, &covers.cache] {
            fs::create_dir_all(folder).with_context(|| format!("making {}", folder.display()))?;
        }
        Ok(covers)
    }

    /// Keeps an image to set as a cover, and returns its name.
    pub fn keep(&self, bytes: &[u8]) -> Result<String> {
        decode(bytes)?;
        let name = hex(&Sha256::digest(bytes))[..32].to_owned();
        let path = self.set.join(&name);
        // Also when it's there, so that it's a new one again to `tidy`.
        let part = self
            .set
            .join(format!("{name}.{}.part", uuid::Uuid::new_v4()));
        fs::write(&part, bytes)?;
        fs::rename(part, path)?;
        Ok(name)
    }

    /// Deletes what nobody needs: resized covers from long ago, which are often of
    /// older versions, and those that were set once, and aren't `in_use`.
    pub fn tidy(&self, in_use: &HashSet<String>) {
        for folder in [&self.cache, &self.set] {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                let made = entry.metadata().and_then(|m| m.modified()).ok();
                let age = made.and_then(|m| SystemTime::now().duration_since(m).ok());
                let name = entry.file_name().to_string_lossy().into_owned();
                let used = folder == &self.set && in_use.contains(&name);
                if !used && age.is_some_and(|age| age > KEPT) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Reads a cover, resized if a width is given.
    pub fn read(&self, at: &CoverAt, version: &str, width: Option<u32>) -> Result<Image> {
        let original = || -> Result<Vec<u8>> {
            let path = match at {
                CoverAt::Set(name) => return Ok(files::read(&self.set.join(name), LARGEST_COVER)?),
                CoverAt::File(path) => path,
            };
            let extension = audio::extension(path);
            if extension == "epub" {
                epub::cover(files::open(path)?)
            } else if audio::mime(path).is_some() {
                audio::cover(files::open(path)?, &extension)
            } else {
                Ok(files::read(path, LARGEST_COVER)?)
            }
        };
        let Some(width) = width else {
            let bytes = original()?;
            return Ok(Image {
                mime: kind(&bytes)?.to_mime_type(),
                bytes,
            });
        };
        let width = WIDTHS
            .into_iter()
            .find(|w| *w >= width)
            .unwrap_or(WIDTHS[2]);
        let mime = "image/jpeg";
        // A file's version is of its own, so two can share one.
        let of = match at {
            CoverAt::Set(_) => String::new(),
            CoverAt::File(path) => {
                hex(&Sha256::digest(path.as_os_str().as_encoded_bytes()))[..16].to_owned()
            }
        };
        let cached = self.cache.join(format!("{version}{of}-{width}.jpg"));
        if let Ok(bytes) = fs::read(&cached) {
            return Ok(Image { bytes, mime });
        }
        let image = decode(&original()?)?;
        let image = if image.width() > width {
            image.resize(width, u32::MAX, image::imageops::FilterType::CatmullRom)
        } else {
            image
        };
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, 85).encode_image(&image.into_rgb8())?;
        // Without room for it, it's made again next time.
        let part = self.cache.join(format!("{}.part", uuid::Uuid::new_v4()));
        if fs::write(&part, &bytes)
            .and_then(|()| fs::rename(&part, &cached))
            .is_err()
        {
            let _ = fs::remove_file(part);
        }
        Ok(Image { bytes, mime })
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::new_rgb8(width, height)
            .write_to(&mut bytes, ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn covers_are_kept_and_resized() {
        let folder = tempfile::tempdir().unwrap();
        let covers = Covers::new(folder.path(), &folder.path().join("cache")).unwrap();
        let name = covers.keep(&png(1000, 1500)).unwrap();
        let at = CoverAt::Set(name.clone());
        assert_eq!(covers.read(&at, &name, None).unwrap().mime, "image/png");
        for _ in 0..2 {
            let small = covers.read(&at, &name, Some(300)).unwrap();
            let small = decode(&small.bytes).unwrap();
            assert_eq!((small.width(), small.height()), (400, 600));
        }
        // Long after, the cached one goes, and the set one once nothing has it.
        let old = SystemTime::now() - KEPT - Duration::from_secs(1);
        for path in ["cache", "state/covers"] {
            for entry in fs::read_dir(folder.path().join(path)).unwrap() {
                let file = fs::File::options().write(true).open(entry.unwrap().path());
                file.unwrap().set_modified(old).unwrap();
            }
        }
        covers.tidy(&[name.clone()].into());
        let cached = fs::read_dir(folder.path().join("cache")).unwrap();
        assert_eq!(cached.count(), 0);
        assert!(covers.read(&at, &name, None).is_ok());
        covers.tidy(&HashSet::new());
        assert!(covers.read(&at, &name, None).is_err());
        assert!(covers.keep(&png(9000, 1)).is_err());
        assert!(covers.keep(b"not an image").is_err());
        assert!(covers.keep(b"GIF89a").is_err());
    }
}
