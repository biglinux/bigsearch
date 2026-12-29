//! How file names and text are cut into the terms the indexes hold and the
//! queries look for.
use crate::cjk_tokenizer::CjkFriendlyTokenizer;
use std::path::Path;
use tantivy::Index;
use tantivy::tokenizer::{
    AsciiFoldingFilter, LowerCaser, RemoveLongFilter, TextAnalyzer, Token, TokenFilter,
    TokenStream, Tokenizer,
};

/// Registered analyzer for the `name` field: `NameGrams` of [`name_text`].
/// Its name changes with what it emits, so the on-disk schema differs and
/// the name index rebuilds. A retired name, never to be used again: `name_grams`.
pub(crate) const NGRAM: &str = "name_nfkc";
/// Registered analyzer for the `body` field: CJK-bigram aware with every CJK
/// character alone too, word-splitting otherwise, folded like names
/// ([`ScriptFold`] then ASCII folding). Renamed the same way, and when
/// extraction changes the text it is handed, so the content index rebuilds
/// and every file is read again. Names already used, never to
/// be used again since an index left by an older build would match them:
/// `body_folded`, `body_nfkc`, `body_text`, `body_words`.
pub(crate) const BODY: &str = "body_readable";
/// The analyzer content queries go through: [`BODY`] without the single
/// characters of a CJK run (see [`CjkFriendlyTokenizer`]).
pub(crate) const BODY_QUERY: &str = "body_query";

/// Register the name analyzer: plain grams, because [`name_text`] already
/// folded the text. Folding after cutting the grams changed their length
/// ("ß" -> "ss") and broke every gram across the letter.
pub(crate) fn register_name_tokenizer(index: &Index) {
    index
        .tokenizers()
        .register(NGRAM, TextAnalyzer::builder(NameGrams).build());
}

/// The `name` field's grams: every two- and three-character slice of
/// [`name_text`], and each character of a space-less script alone, since one
/// Chinese or Korean character is often a word.
#[derive(Clone)]
struct NameGrams;

impl Tokenizer for NameGrams {
    type TokenStream<'a> = NameGramStream<'a>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> NameGramStream<'a> {
        NameGramStream {
            text,
            start: 0,
            length: 0,
            token: Token {
                position: 0,
                ..Token::default()
            },
        }
    }
}

/// Like tantivy's `NgramTokenizer`, every token is at position 0: the field
/// keeps no positions.
struct NameGramStream<'a> {
    text: &'a str,
    /// Byte offset of the character the next grams start at.
    start: usize,
    /// Characters in the gram last considered at `start`.
    length: usize,
    token: Token,
}

impl TokenStream for NameGramStream<'_> {
    fn advance(&mut self) -> bool {
        while let Some(first) = self.text[self.start..].chars().next() {
            self.length += 1;
            if self.length == 1 && !crate::cjk_tokenizer::is_unspaced(first) {
                continue;
            }
            if self.length <= 3
                && let Some((at, last)) =
                    self.text[self.start..].char_indices().nth(self.length - 1)
            {
                let end = self.start + at + last.len_utf8();
                self.token.offset_from = self.start;
                self.token.offset_to = end;
                self.token.text.clear();
                self.token.text.push_str(&self.text[self.start..end]);
                return true;
            }
            self.start += first.len_utf8();
            self.length = 0;
        }
        false
    }

    fn token(&self) -> &Token {
        &self.token
    }

    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

/// The text the `name` field indexes and every name comparison reads: folded
/// (see [`crate::fold::fold_lower`]), separators as spaces, and a space at
/// each end. The spaces make the edges of words grams of their own (" go"
/// exists only where a word starts with "go", "go " only where one ends with
/// it), so one or two letters find the names that are those letters
/// ("GO.pdf", "Contrato GO.pdf") instead of every name containing them.
pub(crate) fn name_text(name: &str) -> String {
    let mut text = String::with_capacity(name.len() + 2);
    text.push(' ');
    for word in name_words(name) {
        text.push_str(&word);
        text.push(' ');
    }
    text
}

/// The `stem` term of a file name: its words without the extension, folded and
/// joined by single spaces, what a query for exactly that name joins to.
pub(crate) fn stem_key(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    name_words(&stem).join(" ")
}

/// The folded words of a name or of a name query, split at separators.
pub(crate) fn name_words(text: &str) -> Vec<String> {
    crate::fold::fold_lower(text)
        .split(is_name_separator)
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// What separates the words of a file name: spaces, ASCII punctuation
/// ("relatorio_final-v2.pdf") and the common dashes, quotes and CJK marks.
fn is_name_separator(c: char) -> bool {
    c.is_whitespace()
        || c.is_ascii_punctuation()
        || matches!(
            c,
            '–' | '—'
                | '‐'
                | '·'
                | '•'
                | '«'
                | '»'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '、'
                | '。'
                | '，'
                | '（'
                | '）'
                | '【'
                | '】'
                | '「'
                | '」'
        )
}

/// Register the content word analyzers, for the index and for queries.
pub(crate) fn register_body_tokenizer(index: &Index) {
    for (name, unigrams) in [(BODY, true), (BODY_QUERY, false)] {
        index.tokenizers().register(
            name,
            TextAnalyzer::builder(CjkFriendlyTokenizer { unigrams })
                .filter(RemoveLongFilter::limit(40))
                .filter(LowerCaser)
                .filter(ScriptFold)
                .filter(AsciiFoldingFilter)
                .build(),
        );
    }
}

/// The folding of `fold::fold_script_into` for content words, so a
/// word is indexed and queried the way names are compared: "отчет" finds
/// "Отчёт", "αναφορα" "Αναφορά", "احمد" "أحمد", a decomposed accent its
/// precomposed twin. An Arabic word also loses its article (ال, وال, بال,
/// كال, فال, لل) when three letters or more remain, so "مبيعات" and
/// "المبيعات" are one word.
#[derive(Clone)]
struct ScriptFold;

/// The Arabic article and the prepositions that fuse with it, longest first.
pub(crate) const ARABIC_ARTICLES: &[&str] = &["وال", "بال", "كال", "فال", "ال", "لل"];

impl TokenFilter for ScriptFold {
    type Tokenizer<T: Tokenizer> = ScriptFoldFilter<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        ScriptFoldFilter {
            tokenizer,
            buffer: String::new(),
        }
    }
}

#[derive(Clone)]
struct ScriptFoldFilter<T> {
    tokenizer: T,
    buffer: String,
}

impl<T: Tokenizer> Tokenizer for ScriptFoldFilter<T> {
    type TokenStream<'a> = ScriptFoldStream<'a, T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        ScriptFoldStream {
            tail: self.tokenizer.token_stream(text),
            buffer: &mut self.buffer,
        }
    }
}

struct ScriptFoldStream<'a, T> {
    buffer: &'a mut String,
    tail: T,
}

impl<T: TokenStream> TokenStream for ScriptFoldStream<'_, T> {
    fn advance(&mut self) -> bool {
        if !self.tail.advance() {
            return false;
        }
        let text = &self.tail.token().text;
        if text.is_ascii() {
            return true;
        }
        self.buffer.clear();
        crate::fold::fold_script_into(text, self.buffer);
        if self
            .buffer
            .starts_with(|c: char| ('\u{0600}'..='\u{06FF}').contains(&c))
            && let Some(rest) = ARABIC_ARTICLES
                .iter()
                .find_map(|article| self.buffer.strip_prefix(article))
                .filter(|rest| rest.chars().count() >= 3)
        {
            *self.buffer = rest.to_owned();
        }
        std::mem::swap(&mut self.tail.token_mut().text, self.buffer);
        true
    }

    fn token(&self) -> &Token {
        self.tail.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.tail.token_mut()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grams(text: &str) -> Vec<String> {
        let mut tokenizer = NameGrams;
        let mut stream = tokenizer.token_stream(text);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().text.clone());
        }
        out
    }

    /// The name grams are tantivy's 2- and 3-grams, plus each CJK character.
    #[test]
    fn name_grams_add_cjk_characters() {
        for text in [" relatorio final ", " go ", " a ", "", " ab"] {
            let mut ngram = tantivy::tokenizer::NgramTokenizer::all_ngrams(2, 3).unwrap();
            let mut stream = ngram.token_stream(text);
            let mut expected = Vec::new();
            while stream.advance() {
                expected.push(stream.token().text.clone());
            }
            assert_eq!(grams(text), expected, "for {text:?}");
        }
        assert_eq!(
            grams(" 报告 x"),
            [
                " 报", " 报告", "报", "报告", "报告 ", "告", "告 ", "告 x", " x"
            ]
        );
    }
}
