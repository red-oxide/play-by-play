// SPDX-FileCopyrightText: 2027 Chris Palmer
// SPDX-License-Identifier: AGPL-3.0-only

//! A cover, as an admin could send one or a book have in it.
#![no_main]

use libfuzzer_sys::fuzz_target;
use pbpd::covers;

fuzz_target!(|data: &[u8]| {
    if let Ok(image) = covers::decode(data) {
        assert!(image.width() <= 8000 && image.height() <= 8000);
    }
});
