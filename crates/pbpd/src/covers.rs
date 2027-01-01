// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Finds, checks and resizes covers.

use std::{
    fs,
    io::Cursor,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use sha2::{Digest, Sha256};

use crate::{audio, db::CoverAt, epub, scan::hex};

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

fn kind(bytes: &[u8]) -> Result<ImageFormat> {
    match image::guess_format(bytes)? {
        kind @ (ImageFormat::Jpeg | ImageFormat::Png | ImageFormat::WebP) => Ok(kind),
        _ => bail!("covers have to be JPEG, PNG or WebP"),
    }
}

fn decode(bytes: &[u8]) -> Result<DynamicImage> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), kind(bytes)?);
    // A small file can claim to be huge.
    let mut limits = Limits::default();
    limits.max_image_width = Some(12_000);
    limits.max_image_height = Some(12_000);
    limits.max_alloc = Some(256 * 1024 * 1024);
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
        if !path.exists() {
            let part = self.set.join(format!("{name}.part"));
            fs::write(&part, bytes)?;
            fs::rename(part, path)?;
        }
        Ok(name)
    }

    /// Reads a cover, resized if a width is given.
    pub fn read(&self, at: &CoverAt, version: &str, width: Option<u32>) -> Result<Image> {
        let original = || match at {
            CoverAt::Set(name) => Ok(fs::read(self.set.join(name))?),
            CoverAt::File(path) if audio::extension(path) == "epub" => epub::cover(path),
            CoverAt::File(path) if audio::mime(path).is_some() => audio::cover(path),
            CoverAt::File(path) => Ok(fs::read(path)?),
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
        assert!(covers.keep(b"not an image").is_err());
        assert!(covers.keep(b"GIF89a").is_err());
    }
}
