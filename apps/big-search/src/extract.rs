//! What a document says, whatever wrote it. The first bytes choose the reader and
//! the extension is second; each format's reader is a module here, and
//! `external` runs the programs that read PDF and Word 97-2003 files.
mod archive;
mod epub;
mod external;
mod html;
mod mail;
mod office;
mod pdf;
mod prominent;
mod rtf;

use crate::fold::{fold_lower, fold_lower_into};
use crate::regular_file::{self, OpenedFile};
use crate::settings::office_max_input_bytes;
pub use html::html_text;
use html::{decode_entities, html_element};
pub use mail::mail_text;
pub use office::{office_text_from_reader, xml_text_lines};
pub use rtf::rtf_text;
use std::io::Read;
use std::path::Path;

/// Adaptive cap on extracted text per file, sized by the machine's memory to
/// bound index and memory cost. `BIG_SEARCH_EXTRACT_MAX_MB` or config
/// `[defaults].extract_max_mb` can override the automatic value.
pub(crate) fn max_extract_bytes() -> usize {
    crate::settings::extract_max_bytes()
}

fn is_text_ext(ext: &str) -> bool {
    matches!(
        ext,
        // documents / data
        "txt" | "text" | "md" | "markdown" | "rst" | "org" | "log"
            | "csv" | "tsv" | "tex" | "bib" | "json" | "jsonl" | "ndjson"
            | "yaml" | "yml" | "toml" | "ini" | "conf" | "cfg" | "properties" | "env" | "desktop"
            // markup / web
            | "html" | "htm" | "xhtml" | "xml" | "svg" | "css" | "scss" | "sass"
            // subtitles
            | "srt" | "vtt"
            // code
            | "rs" | "py" | "vala" | "c" | "h" | "cpp" | "cc" | "cxx" | "hpp"
            | "js" | "mjs" | "cjs" | "ts" | "tsx" | "jsx" | "sh" | "bash" | "zsh" | "fish"
            | "go" | "java" | "kt" | "kts" | "rb" | "php" | "pl" | "pm" | "lua" | "sql"
            | "swift" | "dart" | "hs" | "ml" | "r" | "jl" | "nim" | "zig"
    )
}

pub(crate) fn is_text_like_ext(ext: &str) -> bool {
    is_text_ext(ext) || ext == "pdf"
}

/// Whether `path` is a file we attempt content extraction for.
pub(crate) fn is_content_path(path: &Path) -> bool {
    ext_of(path).is_some_and(|ext| Reader::of_ext(&ext).is_some())
}

/// What reads a document's text.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reader {
    Text,
    Html,
    Pdf,
    Office,
    Epub,
    Mail,
    Rtf,
    /// Word 97-2003.
    Word,
}

/// First bytes read to tell a document's type: poppler looks for a PDF's header
/// as far.
const OPENING_BYTES: u64 = 1024;

impl Reader {
    fn of_ext(ext: &str) -> Option<Self> {
        Some(match ext {
            "html" | "htm" | "xhtml" => Self::Html,
            "pdf" => Self::Pdf,
            "docx" | "odt" | "ods" | "odp" | "pptx" | "xlsx" => Self::Office,
            "epub" => Self::Epub,
            "eml" => Self::Mail,
            "rtf" => Self::Rtf,
            "doc" => Self::Word,
            ext if is_text_ext(ext) => Self::Text,
            _ => return None,
        })
    }

    /// The type a document's first bytes declare.
    fn of_opening(opening: &[u8]) -> Option<Self> {
        if opening.starts_with(b"%PDF-") {
            return Some(Self::Pdf);
        }
        if opening.starts_with(&[0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1]) {
            return Some(Self::Word);
        }
        let page = opening
            .trim_prefix(b"\xEF\xBB\xBF".as_slice())
            .trim_ascii_start();
        if page.starts_with(b"{\\rtf") {
            return Some(Self::Rtf);
        }
        [&b"<!doctype html"[..], b"<html"]
            .iter()
            .any(|tag| {
                page.get(..tag.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(tag))
            })
            .then_some(Self::Html)
    }
}

/// What `read` gives for `path` with the reader its first bytes ask for, or
/// else its extension: programs save web pages, RTF and PDF under `.doc`, and
/// downloads keep a wrong name. A document that declares no type, or whose
/// extension says text, is read as plain text when that reader finds nothing.
/// Every document with a known extension is read through here, so that its text
/// is read once; [`content_for_mime`] reads the others.
fn read_document<T>(path: &Path, ext: &str, read: impl Fn(Reader) -> Option<T>) -> Option<T> {
    let by_ext = Reader::of_ext(ext)?;
    let mut opening = Vec::new();
    regular_file::open(path)?
        .take(OPENING_BYTES)
        .read_to_end(&mut opening)
        .ok()?;
    let declared = Reader::of_opening(&opening)
        .or_else(|| {
            // Scanners and mail gateways leave bytes before the header.
            (by_ext == Reader::Pdf && memchr::memmem::find(&opening, b"%PDF-").is_some())
                .then_some(Reader::Pdf)
        })
        .or_else(|| {
            (matches!(by_ext, Reader::Word | Reader::Rtf) && opening.starts_with(b"PK\x03\x04"))
                .then_some(Reader::Office)
        });
    let reader = match (declared, by_ext) {
        // A page under a text name (a template, a script) is its source.
        (Some(Reader::Html), Reader::Text) => Reader::Text,
        (Some(declared), _) => declared,
        // Nothing but OLE2 is for `antiword`; old README files end in `.doc` too.
        (None, Reader::Word) => Reader::Text,
        (None, by_ext) => by_ext,
    };
    read(reader).or_else(|| {
        let may_be_text = (declared.is_none() || by_ext == Reader::Text) && !looks_binary(&opening);
        (may_be_text && reader != Reader::Text)
            .then(|| read(Reader::Text))
            .flatten()
    })
}

/// The text of a document read whole by `reader`, and the title it declares.
fn read_titled(path: &Path, reader: Reader) -> Option<(String, Option<String>)> {
    match reader {
        Reader::Epub => epub::read_epub(path),
        Reader::Mail => mail_text(&read_capped_bytes(path)?),
        Reader::Rtf => rtf_text(&read_capped_bytes(path)?),
        Reader::Word if !exceeds_cap(path, office_max_input_bytes()) => {
            read_word(path).map(|text| (text, None))
        }
        _ => None,
    }
}

/// The text of a Word 97-2003 document, a paragraph per line.
fn read_word(path: &Path) -> Option<String> {
    let options = ["-m", "UTF-8.txt", "-w", "0"];
    let bytes = external::run_capped("antiword", path, max_extract_bytes(), &options)?;
    within_cap(lossy_utf8(bytes))
}

/// Whether the file is over an input cap of the settings, where 0 is none.
fn exceeds_cap(path: &Path, cap: u64) -> bool {
    cap > 0 && std::fs::metadata(path).is_ok_and(|found| found.len() > cap)
}

/// `text` cut to the extraction cap, or `None` when it is blank.
fn within_cap(mut text: String) -> Option<String> {
    text.truncate(text.floor_char_boundary(max_extract_bytes()));
    (!text.trim().is_empty()).then_some(text)
}

/// A text-like file's bytes, when it is within the text input cap; read up to
/// the extraction cap.
fn read_capped_bytes(path: &Path) -> Option<Vec<u8>> {
    let file = regular_file::open(path)?;
    let size = text_input_size(&file)?;
    let cap = max_extract_bytes();
    // Sized up front: a text file is read whole, and growth copies it.
    let mut buf = Vec::with_capacity(size.min(cap as u64) as usize);
    file.take(cap as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// The extension of `path` without the dot, ASCII-lowercased; `None` when it
/// has none or it is not UTF-8.
pub(crate) fn ext_of(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// Extracted text for `path`, or `None` if not eligible / not extractable.
pub fn content(path: &Path) -> Option<String> {
    let ext = ext_of(path)?;
    read_document(path, &ext, |reader| match reader {
        Reader::Text => read_text(path),
        Reader::Html => read_text(path).map(|html| html_text(&html)),
        Reader::Pdf => pdf::read(path),
        Reader::Office => office::read_office(path, &ext),
        Reader::Epub | Reader::Mail | Reader::Rtf | Reader::Word => {
            read_titled(path, reader).map(|(text, _)| text)
        }
    })
}

/// What `big-docinfo` reads from a file: its text with paragraphs as lines, the
/// title its metadata declares, and the lines it sets in large type.
pub struct Described {
    pub text: String,
    pub declared_title: Option<String>,
    /// Largest type first; see [`prominent`].
    pub prominent: Vec<String>,
}

/// [`content`] (a PDF's opening pages only), with what the file says about its
/// own title.
pub fn described(path: &Path) -> Option<Described> {
    let ext = ext_of(path)?;
    read_document(path, &ext, |reader| {
        let (text, declared_title, prominent) = match reader {
            Reader::Text => {
                let text = read_text(path)?;
                let headings = match ext.as_str() {
                    "md" | "markdown" => markdown_headings(&text),
                    _ => Vec::new(),
                };
                (text, None, headings)
            }
            Reader::Html => {
                let html = read_text(path)?;
                (
                    html_text(&html),
                    html_element(&html, "title"),
                    html_element(&html, "h1").into_iter().collect(),
                )
            }
            Reader::Pdf => {
                let (text, title) = pdf::read_titled(path)?;
                (text, title, prominent::prominent_lines(path, "pdf"))
            }
            Reader::Office => {
                let text = office::read_office(path, &ext)?;
                let format = office::office_format(&archive::open_archive(path)?, &ext);
                (
                    text,
                    office::office_declared_title(path, format),
                    prominent::prominent_lines(path, format),
                )
            }
            Reader::Epub | Reader::Mail | Reader::Rtf | Reader::Word => {
                let (text, title) = read_titled(path, reader)?;
                (text, title, Vec::new())
            }
        };
        Some(Described {
            text,
            declared_title,
            prominent,
        })
    })
}

/// ATX headings of a Markdown text, first level before second: "# Title".
fn markdown_headings(text: &str) -> Vec<String> {
    let level = |n: usize| {
        text.lines()
            .filter_map(move |line| {
                let rest = line.strip_prefix(&"#".repeat(n))?.strip_prefix(' ')?;
                let heading = rest.trim().trim_end_matches('#').trim();
                (!heading.is_empty()).then(|| heading.to_owned())
            })
            .take(3)
    };
    level(1).chain(level(2)).collect()
}

/// Extract text for a file identified by content sniffing (no usable extension):
/// PDF via `pdftotext`, HTML as its readable text, anything else `text/*` as
/// plain text. Used by the metadata pass so an extension-less document is still
/// full-text searchable.
pub(crate) fn content_for_mime(path: &Path, mime: &str) -> Option<String> {
    if mime == "application/pdf" {
        pdf::read(path)
    } else if mime == "text/html" {
        read_text(path).map(|html| html_text(&html))
    } else if mime.starts_with("text/") {
        read_text(path)
    } else {
        None
    }
}

/// Read a text file up to the adaptive extraction cap; reject binary NULs.
fn read_text(path: &Path) -> Option<String> {
    text_from_bytes(read_capped_bytes(path)?).map(|mut text| {
        text.truncate(text.floor_char_boundary(max_extract_bytes()));
        text
    })
}

/// The size of a text file, or `None` when it is over the input cap.
fn text_input_size(file: &OpenedFile) -> Option<u64> {
    let size = file.size().ok()?;
    let cap = crate::settings::text_max_input_bytes();
    (cap == 0 || size <= cap).then_some(size)
}

/// A blob with no text in it: empty, or holding a NUL byte early on.
fn looks_binary(buf: &[u8]) -> bool {
    buf.is_empty() || memchr::memchr(0, &buf[..buf.len().min(8192)]).is_some()
}

/// `bytes` as text, each invalid UTF-8 sequence as U+FFFD; valid text, nearly
/// all of it, becomes the string without a copy. `String::from_utf8_lossy_owned`
/// validates through `Utf8Chunks`, without `from_utf8`'s word-at-a-time ASCII
/// path.
pub(crate) fn lossy_utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(std::string::FromUtf8Error::into_utf8_lossy)
}

/// Decode a text blob: reject empty or binary (NUL in the first chunk), else
/// UTF-8, lossily where it has to be. Split out from `read_text` so the decode
/// path is fuzzable; it is the path `read_text` really takes, so what the
/// fuzzer drives is what runs.
///
/// The bytes are consumed so valid UTF-8, almost every file, becomes the
/// string without a second copy.
pub fn text_from_bytes(buf: Vec<u8>) -> Option<String> {
    if looks_binary(&buf) {
        return None;
    }
    Some(lossy_utf8(buf))
}

/// 1-based page (PDF) / slide (PPTX) numbers whose text contains *all* `terms`.
/// Empty for formats without fixed pages (docx/odt flow, txt, …).
///
/// One page at a time, and only the number is kept. The text of a big PDF is
/// tens of megabytes; holding every page in memory to answer with a handful of
/// integers is work this service cannot afford.
pub fn pages_with(path: &Path, terms: &[String]) -> Vec<usize> {
    let Some(ext) = ext_of(path) else {
        return Vec::new();
    };
    let folded: Vec<String> = terms
        .iter()
        .map(|t| fold_lower(t))
        .filter(|t| !t.is_empty())
        .collect();
    if folded.is_empty() {
        return Vec::new();
    }
    let mut pages = PageMatcher {
        terms: &folded,
        folded_page: String::new(),
        page: 0,
        hits: Vec::new(),
    };
    match ext.as_str() {
        "pdf" => pdf::for_each_page(path, &mut |text| pages.test(text)),
        "pptx" => office::for_each_pptx_slide(path, &mut |text| pages.test(text)),
        "docx" | "odt" | "ods" | "odp" => {
            let (part, break_tag): (&str, &str) = if ext == "docx" {
                ("word/document.xml", "w:lastRenderedPageBreak")
            } else {
                ("content.xml", "text:soft-page-break")
            };
            // No break markers → page layout unknown (the app didn't cache it).
            // Report no page rather than guessing "page 1". PDF and PPTX page
            // numbers stay reliable.
            if !office::for_each_office_page(path, part, break_tag, &mut |text| pages.test(text)) {
                return Vec::new();
            }
        }
        _ => return Vec::new(),
    }
    pages.hits
}

/// Counts pages as they go past and keeps the numbers of the ones that hold
/// every term. The folded text of the current page is the only text it holds.
struct PageMatcher<'a> {
    terms: &'a [String],
    folded_page: String,
    page: usize,
    hits: Vec<usize>,
}

impl PageMatcher<'_> {
    fn test(&mut self, text: &str) {
        self.page += 1;
        self.folded_page.clear();
        fold_lower_into(text, &mut self.folded_page);
        if self
            .terms
            .iter()
            .all(|term| self.folded_page.contains(term.as_str()))
        {
            self.hits.push(self.page);
        }
    }
}

#[cfg(test)]
mod tests;
