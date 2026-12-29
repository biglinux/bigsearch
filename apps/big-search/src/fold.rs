//! Case and script folding: the one form names, pages and content words are compared
//! in. Its tables and its order are part of what the indexes hold, so a change renames
//! the analyzers in `analysis`.
use crate::extract::max_extract_bytes;

/// Lowercases and folds `s` so that a word typed by hand finds it: composed as
/// [`compose`] says, accents dropped whether precomposed or not, Latin letters through
/// tantivy's `AsciiFoldingFilter` ("ß" is "ss", "Ł" is "l"), other scripts as
/// [`fold_script_into`] says.
#[must_use]
pub(crate) fn fold_lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    fold_lower_into(s, &mut out);
    out
}

/// [`fold_lower`] appended to a buffer the caller reuses.
pub(crate) fn fold_lower_into(s: &str, out: &mut String) {
    if s.is_ascii() {
        out.extend(s.chars().map(|c| c.to_ascii_lowercase()));
        return;
    }
    let lowered: String = compose(s).chars().flat_map(char::to_lowercase).collect();
    let mut folded = String::with_capacity(lowered.len());
    fold_script_into(&lowered, &mut folded);
    ASCII_FOLDING.with(|analyzer| {
        let mut analyzer = analyzer.borrow_mut();
        let mut stream = analyzer.token_stream(&folded);
        if stream.advance() {
            out.push_str(&stream.token().text);
        }
    });
}

/// `text` in NFKC, which every comparison and every tokenizer starts from: jamo,
/// halfwidth kana, Arabic presentation forms, fullwidth Latin and ligatures become the
/// characters people type. Text already in that form is not copied, and a copy stops at
/// [`max_extract_bytes`], since one character can expand eighteenfold ("ﷺ").
///
/// Only runs of non-ASCII text are normalized, each with the ASCII character before it:
/// NFKC composes nothing into an ASCII character from its left, so a cut before one
/// changes nothing.
pub(crate) fn compose(text: &str) -> std::borrow::Cow<'_, str> {
    use unicode_normalization::{IsNormalized, UnicodeNormalization, is_nfkc_quick};
    let bytes = text.as_bytes();
    let cap = max_extract_bytes();
    // Created at the first run that changes; `text[copied..]` is not in it yet.
    let mut out: Option<String> = None;
    let mut copied = 0;
    let mut at = 0;
    while let Some(non_ascii) = first_non_ascii(&bytes[at..]).map(|i| at + i) {
        // The ASCII character before a run may take its combining marks.
        let start = non_ascii.saturating_sub(1).max(at);
        let end = bytes[non_ascii..]
            .iter()
            .position(u8::is_ascii)
            .map_or(bytes.len(), |i| non_ascii + i);
        let run = &text[start..end];
        if is_nfkc_quick(run.chars()) != IsNormalized::Yes {
            let out = out.get_or_insert_with(|| String::with_capacity(text.len().min(cap)));
            if !push_str_within_cap(out, &text[copied..start], cap)
                || !push_within_cap(out, run.nfkc(), cap)
            {
                return std::borrow::Cow::Owned(std::mem::take(out));
            }
            copied = end;
        }
        at = end;
    }
    match out {
        None => std::borrow::Cow::Borrowed(text),
        Some(mut out) => {
            push_str_within_cap(&mut out, &text[copied..], cap);
            std::borrow::Cow::Owned(out)
        }
    }
}

/// [`push_within_cap`] for normalized text, copied whole when it fits.
fn push_str_within_cap(out: &mut String, text: &str, cap: usize) -> bool {
    if out.len() + text.len() <= cap {
        out.push_str(text);
        return true;
    }
    push_within_cap(out, text.chars(), cap)
}

/// Pushes `chars` while they fit in `cap` bytes; false at the first that does not.
fn push_within_cap(out: &mut String, chars: impl Iterator<Item = char>, cap: usize) -> bool {
    for c in chars {
        if out.len() + c.len_utf8() > cap {
            return false;
        }
        out.push(c);
    }
    true
}

/// The index of the first byte above ASCII, searched 16 bytes at a time.
fn first_non_ascii(bytes: &[u8]) -> Option<usize> {
    let (blocks, _) = bytes.as_chunks::<16>();
    let ascii_blocks = blocks
        .iter()
        .position(|block| !block.is_ascii())
        .unwrap_or(blocks.len());
    let skipped = ascii_blocks * 16;
    bytes[skipped..]
        .iter()
        .position(|b| !b.is_ascii())
        .map(|i| skipped + i)
}

/// Folds what `AsciiFoldingFilter` leaves: combining marks, vowel signs and tatweel
/// dropped; "ё" as "е"; Greek without accents and "ς" as "σ"; Arabic and Persian
/// letters typed for one another as one; traditional Chinese characters as simplified.
/// `lowered` must be lowercase.
pub(crate) fn fold_script_into(lowered: &str, out: &mut String) {
    for c in lowered.chars() {
        match c {
            '\u{0300}'..='\u{036F}' | '\u{064B}'..='\u{065F}' | '\u{0670}' | '\u{0640}' => {}
            'ё' => out.push('е'),
            'ς' => out.push('σ'),
            'ά' => out.push('α'),
            'έ' => out.push('ε'),
            'ή' => out.push('η'),
            'ί' | 'ϊ' | 'ΐ' => out.push('ι'),
            'ό' => out.push('ο'),
            'ύ' | 'ϋ' | 'ΰ' => out.push('υ'),
            'ώ' => out.push('ω'),
            'أ' | 'إ' | 'آ' | 'ٱ' => out.push('ا'),
            'ى' | 'ی' => out.push('ي'),
            'ک' => out.push('ك'),
            'ة' => out.push('ه'),
            c => out.push(crate::simplified_chinese::simplified(c)),
        }
    }
}

thread_local! {
    /// Gives the whole text as one token through `AsciiFoldingFilter`.
    static ASCII_FOLDING: std::cell::RefCell<tantivy::tokenizer::TextAnalyzer> =
        std::cell::RefCell::new(
            tantivy::tokenizer::TextAnalyzer::builder(tantivy::tokenizer::RawTokenizer::default())
                .filter(tantivy::tokenizer::AsciiFoldingFilter)
                .build(),
        );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The oracle is `nfkc()` over the whole text, for every string of up to four
    /// characters from marks of several combining classes, jamo, compatibility
    /// characters and ASCII.
    #[test]
    fn composed_runs_equal_whole_text_nfkc() {
        use unicode_normalization::UnicodeNormalization;
        const ALPHABET: [char; 22] = [
            'a', 'e', 'n', ' ', 'é', '\u{0301}', '\u{0327}', '\u{0323}', '\u{0315}', '\u{0345}',
            '\u{1100}', '\u{1161}', '\u{11A8}', '\u{AC00}', '\u{FB01}', '\u{2026}', '\u{00A0}',
            '\u{FF21}', '\u{304B}', '\u{3099}', '\u{0F73}', '\u{1E0B}',
        ];
        let mut text = String::new();
        let mut digits = [0usize; 4];
        for len in 1..=digits.len() {
            let combinations = ALPHABET.len().pow(u32::try_from(len).unwrap());
            for mut n in 0..combinations {
                text.clear();
                for digit in &mut digits[..len] {
                    *digit = n % ALPHABET.len();
                    n /= ALPHABET.len();
                    text.push(ALPHABET[*digit]);
                }
                let whole: String = text.nfkc().collect();
                assert_eq!(compose(&text), whole, "{}", text.escape_unicode());
            }
        }
    }

    #[test]
    fn composed_text_stops_at_extraction_cap() {
        let _lock = crate::test_env::env_lock();
        let _cap = crate::test_env::EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");
        let cap = max_extract_bytes();
        // U+FDFA is 3 bytes and 33 under NFKC.
        let text = "\u{FDFA}".repeat(cap / 3);
        let composed = compose(&text);
        assert!(composed.len() <= cap && composed.len() > cap - 33);
    }

    #[test]
    fn folding_matches_what_people_type() {
        for (written, typed) in [
            ("Relatório FINAL 2026", "relatorio final 2026"),
            ("Relato\u{301}rio", "relatorio"),
            ("ÇÃO çao ÑÖÜ", "cao cao nou"),
            ("Straße GROSS", "strasse gross"),
            ("Łódź Ørsted Æble", "lodz orsted aeble"),
            ("İstanbul ılık", "istanbul ilik"),
            ("Отчёт ЁЛКА", "отчет елка"),
            ("Αναφορά ΟΔΟΣ οδός", "αναφορα οδοσ οδοσ"),
            ("أحمد مُحَمَّد مستشفى", "احمد محمد مستشفي"),
            ("مدرسة کتاب فارسی", "مدرسه كتاب فارسي"),
            ("中文内容 ABC", "中文内容 abc"),
            ("會議記錄 资料庫", "会议记录 资料库"),
            ("\u{1112}\u{1161}\u{11AB}\u{1100}\u{116E}\u{11A8}", "한국"),
            ("テ\u{3099}ータ ﾃﾞｰﾀ", "データ データ"),
            ("ＡＢＣ１２ ﬁle", "abc12 file"),
            ("ﻣﺮﺣﺒﺎ \u{F900}", "مرحبا 岂"),
            ("🙂 EMOJI", "🙂 emoji"),
            ("", ""),
        ] {
            assert_eq!(fold_lower(written), typed, "for {written:?}");
        }
    }
}
