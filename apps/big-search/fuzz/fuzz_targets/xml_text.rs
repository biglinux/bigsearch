#![no_main]
//! Fuzz the reader of XML text. It must not panic, hang or take unbounded memory.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // The bytes as they come: the decoder has a branch for invalid UTF-8.
    let mut out = String::new();
    big_search::extract::xml_text_lines(data, &mut out);
});
