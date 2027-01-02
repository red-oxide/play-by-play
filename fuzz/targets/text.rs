// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! Details as files and folders spell them, and HTML.
#![no_main]

use std::path::Path;

use libfuzzer_sys::fuzz_target;
use pbpd::{details, epub, html};

fuzz_target!(|text: &str| {
    for piece in html::pieces(text) {
        if let html::Piece::Open(tag) = piece {
            assert!(tag.attributes().count() <= text.len());
        }
    }
    assert!(html::unescape(text).len() <= text.len());
    if let Some(plain) = details::plain_text(text) {
        assert!(!plain.trim().is_empty());
    }
    let _ = epub::from_opf(text);
    epub::decode(text);
    details::year(text);
    details::isbn(text);
    details::series(text);
    details::people(text);
    details::letters(text);
    let (one, other) = text.split_at(text.floor_char_boundary(text.len() / 2));
    assert_eq!(
        details::natural(one, other),
        details::natural(other, one).reverse()
    );
    for is_file in [true, false] {
        let found = details::from_path(Path::new(text), is_file);
        found.keys();
        found.sort_title();
    }
    if let Some(found) = details::from_json(text) {
        let found = found.within_reason();
        // What's stored can be read back.
        let stored = serde_json::to_string(&found).unwrap();
        let again: pbpd::model::Details = serde_json::from_str(&stored).unwrap();
        assert!(again == found);
        found.same_book(&found);
    }
});
