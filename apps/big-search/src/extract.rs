//! The text of a document. Its first bytes choose the reader and its extension, if it
//! has one, is second; each format has a module here, and `external` runs the programs
//! that read PDF and Word 97-2003 files.
//!
//! Opening an untrusted path belongs to `regular_file`, media types to `mime`.
mod archive;
mod decode;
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
use std::io::{Read, Seek as _};
use std::path::Path;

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

/// Whether the name lets `path` be a document. One without an extension may be: a PDF
/// can be saved without its `.pdf`.
pub(crate) fn is_content_path(path: &Path) -> bool {
    ext_of(path).is_none_or(|ext| Reader::of_ext(&ext).is_some())
}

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

/// As far as poppler looks for a PDF's header.
const OPENING_BYTES: usize = 1024;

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

/// Reads `path` with the reader its first bytes ask for, else its extension's: programs
/// save web pages, RTF and PDF under `.doc`. A document that declares no type, or whose
/// extension says text, is read as plain text when that reader finds nothing.
fn read_document<T>(
    path: &Path,
    ext: Option<&str>,
    read: impl Fn(Reader, &mut OpenedFile) -> Option<T>,
) -> Option<T> {
    let by_ext = match ext {
        Some(ext) => Some(Reader::of_ext(ext)?),
        None => None,
    };
    let mut file = regular_file::open(path)?;
    // Sized up front: an empty `Vec` costs several more reads for each file.
    let mut opening = Vec::with_capacity(OPENING_BYTES);
    file.by_ref()
        .take(OPENING_BYTES as u64)
        .read_to_end(&mut opening)
        .ok()?;
    let declared = Reader::of_opening(&opening)
        .or_else(|| {
            // Scanners and mail gateways leave bytes before the header.
            (by_ext == Some(Reader::Pdf) && memchr::memmem::find(&opening, b"%PDF-").is_some())
                .then_some(Reader::Pdf)
        })
        .or_else(|| {
            (matches!(by_ext, Some(Reader::Word | Reader::Rtf))
                && opening.starts_with(b"PK\x03\x04"))
            .then_some(Reader::Office)
        });
    let reader = match (declared, by_ext) {
        // A page under a text extension (a template, a script) is indexed as its
        // source.
        (Some(Reader::Html), Some(Reader::Text)) => Reader::Text,
        (Some(declared), _) => declared,
        // A program, most often: none of it is read past here.
        (None, None) if looks_binary(&opening) && decode::utf16(&opening).is_none() => {
            return None;
        }
        // Nothing but OLE2 is for `antiword`; old README files end in `.doc` too.
        (None, None | Some(Reader::Word)) => Reader::Text,
        (None, Some(by_ext)) => by_ext,
    };
    read(reader, &mut file).or_else(|| {
        let may_be_text =
            (declared.is_none() || by_ext == Some(Reader::Text)) && !looks_binary(&opening);
        if !may_be_text || reader == Reader::Text {
            return None;
        }
        // Opened again: a program that found nothing may have lost the disk under it.
        read(Reader::Text, &mut regular_file::open(path)?)
    })
}

/// The document's text and the title it declares; `file` is `path`, open.
fn read_titled(
    path: &Path,
    file: &mut OpenedFile,
    reader: Reader,
) -> Option<(String, Option<String>)> {
    match reader {
        Reader::Epub => epub::read_epub(path),
        Reader::Mail => mail_text(&read_capped_bytes(file)?),
        Reader::Rtf => rtf_text(&read_capped_bytes(file)?),
        Reader::Word if !exceeds_cap(path, office_max_input_bytes()) => {
            read_word(path).map(|text| (text, None))
        }
        _ => None,
    }
}

/// `-w 0` writes each paragraph on one line.
fn read_word(path: &Path) -> Option<String> {
    let options = ["-m", "UTF-8.txt", "-w", "0"];
    let bytes = external::run_capped("antiword", path, max_extract_bytes(), &options)?;
    within_cap(lossy_utf8(bytes))
}

/// A `cap` of 0 is no limit.
fn exceeds_cap(path: &Path, cap: u64) -> bool {
    cap > 0 && std::fs::metadata(path).is_ok_and(|found| found.len() > cap)
}

/// Cuts `text` to the extraction cap; `None` when it is blank.
fn within_cap(mut text: String) -> Option<String> {
    text.truncate(text.floor_char_boundary(max_extract_bytes()));
    (!text.trim().is_empty()).then_some(text)
}

/// The file from its start up to the extraction cap; `None` when it is over the text
/// input cap.
fn read_capped_bytes(file: &mut OpenedFile) -> Option<Vec<u8>> {
    let size = text_input_size(file)?;
    let cap = max_extract_bytes();
    // Sized up front, since growing the buffer copies it.
    let mut buf = Vec::with_capacity(size.min(cap as u64) as usize);
    file.rewind().ok()?;
    file.take(cap as u64).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// ASCII-lowercased, without the dot; `None` when there is none or it is not UTF-8.
pub(crate) fn ext_of(path: &Path) -> Option<String> {
    Some(path.extension()?.to_str()?.to_ascii_lowercase())
}

/// The text of `path`; `None` when no reader takes its extension or it holds none.
pub fn content(path: &Path) -> Option<String> {
    let ext = ext_of(path);
    read_document(path, ext.as_deref(), |reader, file| match reader {
        Reader::Text => read_text(file),
        Reader::Html => read_text(file).map(|html| html_text(&html)),
        Reader::Pdf => pdf::read(path),
        Reader::Office => office::read_office(path, ext.as_deref()?),
        Reader::Epub | Reader::Mail | Reader::Rtf | Reader::Word => {
            read_titled(path, file, reader).map(|(text, _)| text)
        }
    })
}

/// What `big-docinfo` reads from a file.
pub struct Described {
    pub text: String,
    pub declared_title: Option<String>,
    /// The lines set in large type, largest first.
    pub prominent: Vec<String>,
}

/// [`content`] with what the file says about its own title; a PDF gives its opening and
/// closing pages only.
pub fn described(path: &Path) -> Option<Described> {
    let ext = ext_of(path)?;
    read_document(path, Some(&ext), |reader, file| {
        let (text, declared_title, prominent) = match reader {
            Reader::Text => {
                let text = read_text(file)?;
                let headings = match ext.as_str() {
                    "md" | "markdown" => markdown_headings(&text),
                    _ => Vec::new(),
                };
                (text, None, headings)
            }
            Reader::Html => {
                let html = read_text(file)?;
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
                let (text, title) = read_titled(path, file, reader)?;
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

/// ATX headings (`# Title`), at most three of each level, first level before second.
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

fn read_text(file: &mut OpenedFile) -> Option<String> {
    text_from_bytes(read_capped_bytes(file)?).map(|mut text| {
        text.truncate(text.floor_char_boundary(max_extract_bytes()));
        text
    })
}

/// `None` when the file is over the text input cap.
fn text_input_size(file: &OpenedFile) -> Option<u64> {
    let size = file.size().ok()?;
    let cap = crate::settings::text_max_input_bytes();
    (cap == 0 || size <= cap).then_some(size)
}

fn looks_binary(buf: &[u8]) -> bool {
    buf.is_empty() || memchr::memchr(0, &buf[..buf.len().min(8192)]).is_some()
}

/// Each invalid UTF-8 sequence becomes U+FFFD. `String::from_utf8_lossy_owned` lacks
/// `from_utf8`'s word-at-a-time ASCII path.
pub(crate) fn lossy_utf8(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).unwrap_or_else(std::string::FromUtf8Error::into_utf8_lossy)
}

/// `None` for an empty or binary blob. Public for the fuzz targets.
pub fn text_from_bytes(buf: Vec<u8>) -> Option<String> {
    if let Some(text) = decode::utf16(&buf) {
        return Some(text);
    }
    (!looks_binary(&buf)).then(|| decode::undeclared(buf))
}

/// The 1-based pages (PDF, documents that record page breaks) or slides (PPTX) whose
/// text holds every term. One page's text is held at a time: a PDF's runs to tens of
/// megabytes.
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
            // Without a break marker the page layout is unknown: report no page, since
            // page 1 would be a guess.
            if !office::for_each_office_page(path, part, break_tag, &mut |text| pages.test(text)) {
                return Vec::new();
            }
        }
        _ => return Vec::new(),
    }
    pages.hits
}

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
