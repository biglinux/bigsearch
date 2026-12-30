#![no_main]
//! Fuzz the plain-text reader: the refusal of binary files and the lossy UTF-8
//! decoding. It must not panic.
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let _ = big_search::extract::text_from_bytes(data.to_vec());
});
