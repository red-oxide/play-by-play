// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Places in the audio and the text that are the same: whatever the chapters are,
//! going further in one never goes back in the other, or out of the book.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pbpd::{
    align::Alignment,
    model::{Chapter, Heading, TextIndex},
};

const TITLES: [&str; 8] = [
    "Chapter 1",
    "Chapter Two",
    "III",
    "Prologue",
    "",
    "Part 1",
    "4. Home",
    "é",
];

fuzz_target!(|data: &[u8]| {
    let mut bytes = data.iter().copied();
    let mut next = || bytes.next().unwrap_or_default();
    let duration = f64::from(next()) * 20.0 + 0.5;
    let length = u64::from(next()) * 50 + 1;
    let (chapters, headings, by_hand) = (next() % 40, next() % 40, next() % 8);
    let share = |byte: u8| f64::from(byte) / 256.0;
    // What files say is in order by then, but chapters can share a start.
    let mut starts: Vec<f64> = (0..chapters).map(|_| share(next()) * duration).collect();
    starts.sort_by(f64::total_cmp);
    let title = |byte: u8| TITLES[usize::from(byte) % TITLES.len()].to_owned();
    let chapters: Vec<Chapter> = starts
        .into_iter()
        .map(|start| Chapter {
            title: title(next()),
            start,
        })
        .collect();
    let headings = (0..headings).map(|_| Heading {
        title: title(next()),
        depth: usize::from(next() % 4),
        href: String::new(),
        start: (share(next()) * length as f64) as u64,
    });
    let index = TextIndex {
        documents: Vec::new(),
        headings: headings.collect(),
        length,
    };
    let by_hand: Vec<(f64, f64)> = (0..by_hand)
        .map(|_| (share(next()) * duration, share(next()) * length as f64))
        .collect();
    let Some(map) = Alignment::new(duration, &chapters, &index, &by_hand) else {
        return;
    };
    let (mut text, mut audio) = (0.0, 0.0);
    for step in 0..=64 {
        let at = f64::from(step) / 64.0;
        let (new_text, new_audio) = (map.to_text(at * duration), map.to_audio(at * length as f64));
        assert!(
            new_text >= text && new_text <= length as f64,
            "{new_text} after {text}"
        );
        assert!(
            new_audio >= audio && new_audio <= duration,
            "{new_audio} after {audio}"
        );
        (text, audio) = (new_text, new_audio);
    }
});
