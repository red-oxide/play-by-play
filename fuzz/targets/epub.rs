// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! An ebook: any bytes, or the files of one, which gets past the ZIP sooner.
#![no_main]

use std::io::{Cursor, Write};

use libfuzzer_sys::fuzz_target;
use pbpd::{epub, model::TextPlace};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const CONTAINER: &[u8] =
    br#"<container><rootfiles><rootfile full-path="O/c.opf"/></rootfiles></container>"#;

fn zipped(data: &[u8]) -> Vec<u8> {
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
    let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
    let names = [
        "O/c.opf",
        "O/nav.xhtml",
        "O/toc.ncx",
        "O/a.xhtml",
        "O/b.xhtml",
        "O/c.jpg",
    ];
    let files = data.split(|b| *b == 0);
    for (name, file) in [("META-INF/container.xml", CONTAINER)]
        .into_iter()
        .chain(names.into_iter().zip(files))
    {
        zip.start_file(name, options).unwrap();
        zip.write_all(file).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fuzz_target!(|data: &[u8]| {
    let Some((kind, data)) = data.split_first() else {
        return;
    };
    let book = if kind % 2 == 0 {
        data.to_vec()
    } else {
        zipped(data)
    };
    let _ = epub::cover(Cursor::new(&book));
    let Ok(info) = epub::read(Cursor::new(&book)) else {
        return;
    };
    let index = info.index;
    let mut end = 0;
    for document in &index.documents {
        assert_eq!(document.start, end);
        end += document.length;
    }
    assert_eq!(end, index.length);
    assert!(index.headings.iter().all(|h| h.start <= end));
    for document in index.documents.iter().take(10) {
        for progression in [0.0, 0.5, 1.0] {
            let place = TextPlace {
                href: Some(document.href.clone()),
                progression: Some(progression),
                ..TextPlace::default()
            };
            if let Some(offset) = index.offset(&place) {
                assert!((0.0..=end as f64).contains(&offset));
            }
        }
    }
    let _ = info.details.within_reason();
});
