//! The tokenizer of content: words, and overlapping bigrams for scripts written without
//! spaces (Han, kana, Hangul, Thai, Lao, Khmer, Myanmar). A word tokenizer would index
//! a whole sentence of those as one token; as bigrams (中文内容 is 中文, 文内, 内容) a query of
//! two characters or more matches anywhere, with no dictionary.
//!
//! Every other script is split into alphanumeric words as tantivy's `SimpleTokenizer`
//! does. Folding belongs to `fold`, the analyzer chain to `analysis`.
use tantivy::tokenizer::{Token, TokenStream, Tokenizer};

/// Whether `c` belongs to a script written without spaces between words. Punctuation
/// and symbols do not: they separate runs.
pub(crate) fn is_unspaced(c: char) -> bool {
    matches!(c as u32,
        0x0E00..=0x0E7F      // Thai
        | 0x0E80..=0x0EFF    // Lao
        | 0x1000..=0x109F    // Myanmar (Burmese)
        | 0x1780..=0x17FF    // Khmer
        | 0x3400..=0x4DBF    // CJK Ext A
        | 0x4E00..=0x9FFF    // CJK Unified Ideographs
        | 0xF900..=0xFAFF    // CJK Compatibility Ideographs
        | 0x20000..=0x2A6DF  // CJK Ext B
        | 0x3040..=0x309F    // Hiragana
        | 0x30A0..=0x30FF    // Katakana
        | 0xAC00..=0xD7AF,   // Hangul syllables
    )
}

/// A combining mark is part of the word it follows, so a decomposed accent
/// ("relato\u{301}rio") does not cut the word in two before it is folded away. It never
/// starts a word.
fn is_combining_mark(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

#[cfg(test)]
fn mk(text: String, from: usize, to: usize, position: usize) -> Token {
    Token {
        offset_from: from,
        offset_to: to,
        position,
        text,
        position_length: 1,
    }
}

/// The reference the streaming tokenizer is compared with: simpler, but it builds every
/// token of the text up front.
#[cfg(test)]
fn tokenize(text: &str) -> Vec<Token> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut tokens = Vec::new();
    let mut position = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        let (off, c) = chars[i];
        if is_unspaced(c) {
            let mut j = i;
            while j < chars.len() && is_unspaced(chars[j].1) {
                j += 1;
            }
            let run = &chars[i..j];
            if run.len() == 1 {
                tokens.push(mk(c.to_string(), off, off + c.len_utf8(), position));
                position += 1;
            } else {
                // No trailing unigram: a query would then require a character on its
                // own that the document holds only inside a bigram.
                for pair in run.windows(2) {
                    let (b0, c0) = pair[0];
                    let (_, c1) = pair[1];
                    let to = pair[1].0 + c1.len_utf8();
                    tokens.push(mk([c0, c1].iter().collect(), b0, to, position));
                    position += 1;
                }
            }
            i = j;
        } else if c.is_alphanumeric() {
            let start = off;
            let mut word = String::new();
            while i < chars.len() {
                let (_, cj) = chars[i];
                if is_unspaced(cj) || !(cj.is_alphanumeric() || is_combining_mark(cj)) {
                    break;
                }
                word.push(cj);
                i += 1;
            }
            let end = chars.get(i).map_or(text.len(), |&(b, _)| b);
            tokens.push(mk(word, start, end, position));
            position += 1;
        } else {
            i += 1; // separator
        }
    }
    tokens
}

/// Yields one token at a time, so memory does not grow with the body. The cursor is a
/// byte offset because most bodies are mostly ASCII, whose characters are decided from
/// their byte.
pub(crate) struct CjkTokenStream<'a> {
    /// The text as [`crate::fold::compose`] gives it: a decomposed Hangul syllable or
    /// halfwidth kana must be one character before it joins a bigram. Offsets point
    /// into this text.
    text: std::borrow::Cow<'a, str>,
    /// Byte offset of the next character to read, always a character boundary.
    cursor: usize,
    /// The last character of the run being read, and whether the run has given a
    /// bigram. Without `unigrams`, only a run of one character gives a unigram.
    run: Option<(usize, char, bool)>,
    /// For the index: every character of a run is also a token, due before the bigram
    /// it opens.
    unigrams: bool,
    unigram_due: bool,
    position: usize,
    token: Token,
}

impl CjkTokenStream<'_> {
    fn emit(&mut self, from: usize, to: usize) {
        self.token.offset_from = from;
        self.token.offset_to = to;
        self.token.position = self.position;
        self.position += 1;
    }

    fn char_at(&self, offset: usize) -> Option<char> {
        self.text[offset..].chars().next()
    }

    /// Where the word that continues at `from` ends.
    fn word_end(&self, from: usize) -> usize {
        let bytes = self.text.as_bytes();
        let mut end = from;
        while let Some(&byte) = bytes.get(end) {
            if byte.is_ascii() {
                if !byte.is_ascii_alphanumeric() {
                    break;
                }
                end += 1;
                continue;
            }
            match self.char_at(end) {
                Some(next)
                    if !is_unspaced(next)
                        && (next.is_alphanumeric() || is_combining_mark(next)) =>
                {
                    end += next.len_utf8();
                }
                _ => break,
            }
        }
        end
    }

    /// Emits the next token of the run whose last character is `current` at `offset`;
    /// false when the run ended with nothing to emit.
    fn advance_run(&mut self, offset: usize, current: char, emitted: bool) -> bool {
        if self.unigram_due {
            self.unigram_due = false;
            self.token.text.clear();
            self.token.text.push(current);
            self.emit(offset, offset + current.len_utf8());
            return true;
        }
        match self.char_at(self.cursor) {
            Some(next) if is_unspaced(next) => {
                let next_offset = self.cursor;
                self.cursor += next.len_utf8();
                self.run = Some((next_offset, next, true));
                self.unigram_due = self.unigrams;
                self.token.text.clear();
                self.token.text.push(current);
                self.token.text.push(next);
                self.emit(offset, self.cursor);
                true
            }
            _ => {
                self.run = None;
                if emitted || self.unigrams {
                    return false;
                }
                self.token.text.clear();
                self.token.text.push(current);
                self.emit(offset, offset + current.len_utf8());
                true
            }
        }
    }
}

impl TokenStream for CjkTokenStream<'_> {
    fn advance(&mut self) -> bool {
        loop {
            if let Some((offset, current, emitted)) = self.run {
                if self.advance_run(offset, current, emitted) {
                    return true;
                }
                continue;
            }
            let offset = self.cursor;
            let Some(&byte) = self.text.as_bytes().get(offset) else {
                return false;
            };
            if byte.is_ascii() && !byte.is_ascii_alphanumeric() {
                self.cursor += 1;
                continue;
            }
            let Some(current) = self.char_at(offset) else {
                return false;
            };
            self.cursor += current.len_utf8();
            if is_unspaced(current) {
                self.run = Some((offset, current, false));
                self.unigram_due = self.unigrams;
                continue;
            }
            if !current.is_alphanumeric() {
                continue;
            }
            let end = self.word_end(self.cursor);
            self.cursor = end;
            self.token.text.clear();
            self.token.text.push_str(&self.text[offset..end]);
            self.emit(offset, end);
            return true;
        }
    }

    fn token(&self) -> &Token {
        &self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

/// The index and the queries cut runs differently. The index also holds every character
/// of a run alone (`unigrams`), so one typed character is found wherever it stands. A
/// query of two characters or more asks for bigrams only, which already require its
/// characters.
#[derive(Clone)]
pub(crate) struct CjkFriendlyTokenizer {
    pub unigrams: bool,
}

impl Tokenizer for CjkFriendlyTokenizer {
    type TokenStream<'a> = CjkTokenStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        CjkTokenStream {
            text: crate::fold::compose(text),
            cursor: 0,
            run: None,
            unigrams: self.unigrams,
            unigram_due: false,
            position: 0,
            token: Token {
                offset_from: 0,
                offset_to: 0,
                position: 0,
                text: String::with_capacity(16),
                position_length: 1,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn streamed(text: &str) -> Vec<Token> {
        streamed_with(text, false)
    }

    fn streamed_with(text: &str, unigrams: bool) -> Vec<Token> {
        let mut tokenizer = CjkFriendlyTokenizer { unigrams };
        let mut stream = tokenizer.token_stream(text);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().clone());
        }
        out
    }

    fn texts(text: &str) -> Vec<String> {
        streamed(text).into_iter().map(|t| t.text).collect()
    }

    /// A wrong offset misplaces a highlight, and a wrong position breaks phrase
    /// queries.
    #[test]
    fn stream_matches_reference_tokenizer() {
        let corpus = [
            "",
            " ",
            "hello world",
            "relatorio_final-2026.txt",
            "avaliação neuropsicológica às três",
            "Привет мир",
            "مرحبا بالعالم",
            "שלום עולם",
            "中文内容",
            "文",
            "文 abc",
            "报告report2026中文",
            "日本語のテキスト",
            "한국어 문서",
            "ทดสอบภาษาไทย",
            "ພາສາລາວ",
            "ភាសាខ្មែរ",
            "မြန်မာဘာသာ",
            "emoji 🙂 e pontuação!!! ...",
            "a\tb\nc\r\nd",
            "中a文b内c容",
            "  中文  english  中文  ",
            "relato\u{301}rio \u{301}solto ca\u{327}a\u{303}o",
        ];
        for text in corpus {
            let expected = tokenize(&crate::fold::compose(text));
            let got = streamed(text);
            assert_eq!(got.len(), expected.len(), "count for {text:?}");
            for (got, expected) in got.iter().zip(expected.iter()) {
                assert_eq!(got.text, expected.text, "text for {text:?}");
                assert_eq!(got.offset_from, expected.offset_from, "from for {text:?}");
                assert_eq!(got.offset_to, expected.offset_to, "to for {text:?}");
                assert_eq!(got.position, expected.position, "position for {text:?}");
                assert_eq!(
                    got.position_length, expected.position_length,
                    "length for {text:?}"
                );
            }
        }
    }

    /// Errors in the run bookkeeping show only where runs meet again and again.
    #[test]
    fn tokenizers_agree_on_long_body() {
        let mut text = String::new();
        for round in 0..2000 {
            text.push_str("contrato 2026 中文内容 relatório ทดสอบ 文 ");
            text.push_str(&round.to_string());
            text.push_str("日本語!! ");
        }
        let expected = tokenize(&text);
        let got = streamed(&text);
        assert_eq!(got.len(), expected.len());
        assert!(got.len() > 10_000, "corpus too small: {}", got.len());
        for (got, expected) in got.iter().zip(expected.iter()) {
            assert_eq!(
                (&got.text, got.offset_from, got.offset_to, got.position),
                (
                    &expected.text,
                    expected.offset_from,
                    expected.offset_to,
                    expected.position
                )
            );
        }
    }

    #[test]
    fn cjk_run_yields_overlapping_bigrams() {
        assert_eq!(texts("中文内容"), ["中文", "文内", "内容"]);
    }

    #[test]
    fn latin_and_hebrew_split_into_words() {
        assert_eq!(texts("hello world"), ["hello", "world"]);
        assert_eq!(texts("שלום עולם"), ["שלום", "עולם"]);
    }

    #[test]
    fn mixed_script_separates_cjk_from_words() {
        assert_eq!(texts("报告report"), ["报告", "report"]);
    }

    #[test]
    fn decomposed_halfwidth_text_tokenizes_composed() {
        assert_eq!(
            texts("\u{1112}\u{1161}\u{11AB}\u{1100}\u{116E}\u{11A8}어"),
            texts("한국어")
        );
        assert_eq!(texts("ﾃﾞｰﾀﾍﾞｰｽ"), texts("データベース"));
        assert_eq!(texts("テ\u{3099}ータ"), texts("データ"));
    }

    #[test]
    fn index_holds_every_run_character() {
        let indexed: Vec<String> = streamed_with("报告 中文内容 文", true)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(
            indexed,
            [
                "报", "报告", "告", "中", "中文", "文", "文内", "内", "内容", "容", "文"
            ]
        );
        let words: Vec<String> = streamed_with("relatório 2026 中文", true)
            .into_iter()
            .map(|t| t.text)
            .collect();
        assert_eq!(words, ["relatório", "2026", "中", "中文", "文"]);
    }

    #[test]
    fn single_cjk_char_is_a_unigram() {
        assert_eq!(texts("文 abc"), ["文", "abc"]);
    }

    #[test]
    fn thai_run_is_bigrammed() {
        assert_eq!(texts("ทดสอบ"), ["ทด", "ดส", "สอ", "อบ"]);
    }

    #[test]
    fn full_body_analyzer_keeps_cjk_bigrams() {
        use tantivy::tokenizer::{AsciiFoldingFilter, LowerCaser, RemoveLongFilter, TextAnalyzer};
        let mut analyzer = TextAnalyzer::builder(CjkFriendlyTokenizer { unigrams: false })
            .filter(RemoveLongFilter::limit(40))
            .filter(LowerCaser)
            .filter(AsciiFoldingFilter)
            .build();
        let mut stream = analyzer.token_stream("这是中文");
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().text.clone());
        }
        assert!(
            out.contains(&"这是".to_string()),
            "filters dropped CJK: {out:?}"
        );
    }
}
