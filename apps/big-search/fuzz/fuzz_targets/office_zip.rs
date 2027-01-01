#![no_main]
//! Fuzz the OOXML and ODF reader with arbitrary bytes as the zip archive. It must not
//! panic.
use libfuzzer_sys::fuzz_target;
use std::io::Cursor;

fuzz_target!(|data: &[u8]| {
    for ext in ["docx", "odt", "ods", "odp", "pptx", "xlsx"] {
        let _ = big_search::extract::office_text_from_reader(Cursor::new(data), ext);
    }
});
