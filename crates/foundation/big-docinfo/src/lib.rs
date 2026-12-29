//! What a document is, read from its text alone, and a file name built from that.
//!
//! Given the text of a file, [`analyze`] finds the document's kind (contract, invoice,
//! minutes…), the date that identifies it, who it belongs to, its title and a few
//! sentences worth showing, then suggests a file name. Everything is rules and
//! counting. A wrong date in a file name is worse than none, so a field stays `None`
//! unless its evidence wins clearly.
//!
//! - `date`: the date that identifies the document.
//! - `entity`: who it belongs to, and its title.
//! - `highlights`: the sentences shown as a preview.
//! - `kind`: the kind of document, and its word in a file name.
//! - `months`: month names in the languages read.
//! - `name`: the suggested file name.
//! - `text`: folding, words and lines, for all of them.

mod date;
mod entity;
mod highlights;
mod kind;
mod months;
mod name;
mod text;

/// What [`analyze`] found. `None` means the text gave no clear evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocInfo {
    /// Document kind as a stable slug (`contrato`, `nota_fiscal`, `ata`…).
    pub kind: Option<&'static str>,
    /// The date that identifies the document (issue, signature, meeting…), as
    /// `YYYY-MM-DD`.
    pub date: Option<String>,
    /// Who the document belongs to or is about: issuer, party, sender, holder.
    pub entity: Option<String>,
    /// The title as written in the document.
    pub title: Option<String>,
    /// A few sentences of the document itself, in reading order; `None` for one made of
    /// tables and fields, where sentences say little.
    pub highlights: Option<String>,
    /// The suggested file name: date, kind and title, each only with clear evidence,
    /// and the extension as given. `None` when there is neither a title nor a kind that
    /// names a file by itself.
    pub suggested_name: Option<String>,
}

/// What a file says about itself besides its text. Both are hints: a declared title
/// counts only when the text bears it out, and a prominent line only when it reads as a
/// title.
#[derive(Debug, Clone, Copy, Default)]
pub struct Hints<'a> {
    /// The title the file's metadata declares.
    pub declared_title: Option<&'a str>,
    /// Lines set in large type at the opening, largest first.
    pub prominent: &'a [String],
}

/// The score from which a date goes into the file name. A signature stamp or the day an
/// article was received stays below it.
const STRONG_DATE: i32 = 3;

/// Reads `text`, extracted from a file whose extension is `ext`.
#[must_use]
pub fn analyze(text: &str, ext: &str, hints: &Hints<'_>) -> DocInfo {
    let found = kind::by_rules(text);
    let kind = found.map(|(kind, _)| kind);
    let scored = date::scored_date(text);
    // A title shows as written, without the invisible hyphenation points
    // ("rec\u{AD}om\u{AD}men\u{AD}da\u{AD}tion") typeset books leave in their text.
    let title = hints
        .declared_title
        .and_then(|declared| entity::declared_title(declared, text))
        .or_else(|| entity::title(text, hints.prominent))
        .map(|title| title.replace('\u{AD}', ""));
    // The name says the kind only where the title does not.
    let label = found
        .and_then(|(kind, lang)| kind::label(kind, lang))
        .filter(|label| {
            !title
                .as_deref()
                .is_some_and(|t| text::fold_lower(t).contains(&text::fold_lower(label)))
        });
    // Only strong evidence (a signature line, "emitido em", a dateline) dates the name;
    // a weaker date is still in `DocInfo::date`.
    let name_date = scored
        .as_ref()
        .filter(|(_, score)| *score >= STRONG_DATE)
        .map(|(iso, _)| iso.as_str());
    let suggested_name = name::suggested_name(label, title.as_deref(), name_date, ext);
    let date = scored.map(|(iso, _)| iso);
    DocInfo {
        kind,
        entity: entity::main_entity(text, kind),
        highlights: highlights::extract(text),
        suggested_name,
        date,
        title,
    }
}
