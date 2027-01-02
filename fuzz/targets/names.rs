// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Names for files, out of a title, a series and a number, a line each. They have to
//! be just a name, that scans see.
#![no_main]

use std::path::{Component, Path};

use libfuzzer_sys::fuzz_target;
use pbpd::{
    model::{Details, Series},
    organize,
};

fn is_plain(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!((parts.next(), parts.next()), (Some(Component::Normal(one)), None) if one == name)
        && !name.starts_with(['.', '@', '#', ' '])
        && !name.ends_with(['.', ' '])
        && !name
            .chars()
            .any(|c| c.is_control() || "/\\:*?\"<>|".contains(c))
        && name.len() <= 150
}

fuzz_target!(|text: &str| {
    let mut lines = text.lines();
    let mut line = || lines.next().unwrap_or_default().to_owned();
    let details = Details {
        title: line(),
        series: vec![Series {
            name: line(),
            number: Some(line()),
        }],
        ..Details::default()
    };
    let safe = organize::safe(text);
    assert!(safe.is_empty() || is_plain(&safe), "{safe:?}");
    assert_eq!(organize::safe(&safe), safe);
    if let Some((folder, prefix, title)) = organize::names(&details) {
        let folder = folder.to_str().unwrap();
        assert!(folder.is_empty() || is_plain(folder), "{folder:?}");
        assert!(is_plain(&title), "{title:?}");
        let name = format!("{prefix}{title}");
        assert_eq!(Path::new(&name).components().count(), 1, "{name:?}");
        assert!(!name.starts_with(['.', '@', '#']), "{name:?}");
    }
});
