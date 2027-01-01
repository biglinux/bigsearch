//! Bytes to text when the file does not say its encoding, or says one older than
//! Unicode. Of those only Windows-1252 is read: it holds ISO 8859-1 and the letters of
//! Western Europe.
use std::string::FromUtf8Error;

/// Bytes 0x80 to 0x9F, which ISO 8859-1 leaves to controls.
const FROM_0X80: [char; 32] = [
    '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8d}', 'Ž', '\u{8f}',
    '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9d}', 'ž', 'Ÿ',
];

pub(super) fn windows_1252(byte: u8) -> char {
    match byte {
        0x80..=0x9f => FROM_0X80[usize::from(byte - 0x80)],
        _ => char::from(byte),
    }
}

/// The text after a UTF-16 byte order mark; `None` without one.
pub(super) fn utf16(bytes: &[u8]) -> Option<String> {
    let (unit, rest): (fn([u8; 2]) -> u16, _) = match bytes {
        [0xFF, 0xFE, rest @ ..] => (u16::from_le_bytes, rest),
        [0xFE, 0xFF, rest @ ..] => (u16::from_be_bytes, rest),
        _ => return None,
    };
    let (pairs, _) = rest.as_chunks::<2>();
    Some(
        char::decode_utf16(pairs.iter().map(|&pair| unit(pair)))
            .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

/// UTF-8 text, or Windows-1252 where [`reads_as_western`]. In anything else each stray
/// byte becomes U+FFFD, since a wrong guess would index words nobody wrote.
pub(super) fn undeclared(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) if ends_inside_a_character(&error) => error.into_utf8_lossy(),
        Err(error) if reads_as_western(error.as_bytes()) => {
            error.as_bytes().iter().copied().map(windows_1252).collect()
        }
        Err(error) => error.into_utf8_lossy(),
    }
}

/// Whether the text is UTF-8 up to its last character, which a size limit cut. Only an
/// earlier character outside ASCII tells it from a Windows-1252 text ending in a letter.
fn ends_inside_a_character(error: &FromUtf8Error) -> bool {
    let error_at = error.utf8_error();
    error_at.error_len().is_none() && !error.as_bytes()[..error_at.valid_up_to()].is_ascii()
}

/// Whether text that is not UTF-8 looks like a language of Western Europe, whose accented
/// letters come one or two at a time. Another script's letters come in longer runs, and a
/// damaged UTF-8 text has more whole characters than stray bytes.
fn reads_as_western(bytes: &[u8]) -> bool {
    let (mut whole, mut stray) = (0, 0);
    for chunk in bytes.utf8_chunks() {
        whole += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        stray += chunk.invalid().len();
    }
    let (mut in_long, mut in_short) = (0, 0);
    for run in bytes.split(u8::is_ascii) {
        if run.len() <= 2 {
            in_short += run.len();
        } else if run.iter().any(|byte| *byte != run[0]) {
            // One byte repeated is a drawn line, of any encoding.
            in_long += run.len();
        }
    }
    whole <= stray && in_long <= in_short
}
