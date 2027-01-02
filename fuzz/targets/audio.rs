// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! An audio file. The first byte says of which type.
#![no_main]

use std::io::Cursor;

use libfuzzer_sys::fuzz_target;
use pbpd::audio;

const TYPES: [&str; 9] = [
    "m4b", "mp3", "flac", "ogg", "opus", "wav", "aac", "aiff", "wma",
];

// Panics in the crates that read these are caught, and the file is a damaged one. Only
// our own are bugs here.
fuzz_target!(init: {
    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if !panic.location().is_some_and(|at| at.file().contains("/registry/")) {
            report(panic);
        }
    }));
}, |data: &[u8]| {
    let Some((kind, data)) = data.split_first() else {
        return;
    };
    let kind = TYPES[usize::from(*kind) % TYPES.len()];
    let _ = audio::cover(Cursor::new(data), kind);
    if let Ok(info) = audio::read(Cursor::new(data), kind) {
        assert!(info.duration > 0.0 && info.duration.is_finite());
        for chapter in &info.chapters {
            assert!((0.0..info.duration).contains(&chapter.start));
        }
    }
});
