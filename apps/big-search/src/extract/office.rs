//! Text of Word, Excel, PowerPoint and OpenDocument files: the XML parts that
//! hold it, in reading order, and where their pages break.
use super::archive::{
    ARCHIVE_MARKUP_CAPS, attributes, capped_zip, open_archive, push_xml_text, read_part, zip_entry,
    zip_entry_bytes,
};
use super::{max_extract_bytes, within_cap};
use quick_xml::events::{BytesStart, Event};
use std::io::{Read, Seek};
use std::path::Path;
use zip::ZipArchive;

/// Extract text from an OOXML/ODF zip by reading its body XML part(s) as
/// [`xml_text_lines`] lays them out. Capped + entry-scoped (zip-bomb safe).
pub(super) fn read_office(path: &Path, ext: &str) -> Option<String> {
    office_text(open_archive(path)?, ext)
}

/// The text of an office document held in memory, as the fuzz targets give it.
pub fn office_text_from_reader<R: Read + Seek>(reader: R, ext: &str) -> Option<String> {
    office_text(capped_zip(reader)?, ext)
}

fn office_text<R: Read + Seek>(mut zip: ZipArchive<R>, ext: &str) -> Option<String> {
    let parts = text_parts(&zip, office_format(&zip, ext))?;

    let cap = max_extract_bytes();
    // Markup decompressed across all parts: parts of markup with no text would
    // otherwise each cost a full cap of parsing.
    let mut budget = cap.saturating_mul(ARCHIVE_MARKUP_CAPS);
    let mut out = String::new();
    for part in parts {
        if budget == 0 {
            break;
        }
        let Ok(entry) = zip_entry(&mut zip, &part) else {
            continue;
        };
        let Some(xml) = read_part(entry, cap, &mut budget) else {
            continue;
        };
        if part.starts_with(XLSX_SHEET_PREFIX) {
            xlsx_sheet_text(&xml, &mut out);
        } else {
            xml_text_lines(&xml, &mut out);
        }
        if out.len() >= cap {
            break;
        }
    }
    within_cap(out)
}

/// The extension of the format whose main part `zip` holds, for a document saved
/// under another one; `ext` when it holds none.
pub(super) fn office_format<'a, R: Read + Seek>(zip: &ZipArchive<R>, ext: &'a str) -> &'a str {
    let main_parts = [
        ("word/document.xml", "docx"),
        ("ppt/presentation.xml", "pptx"),
        ("xl/workbook.xml", "xlsx"),
        (
            "content.xml",
            if ext.starts_with("od") { ext } else { "odt" },
        ),
    ];
    main_parts
        .into_iter()
        .find(|(part, _)| zip.index_for_name_raw(part.as_bytes()).is_some())
        .map_or(ext, |(_, format)| format)
}

/// The `dc:title` an office document's metadata part declares.
pub(super) fn office_declared_title(path: &Path, ext: &str) -> Option<String> {
    let part = match ext {
        "odt" | "ods" | "odp" => "meta.xml",
        "docx" | "xlsx" | "pptx" => "docProps/core.xml",
        _ => return None,
    };
    let xml = zip_entry_bytes(path, part)?;
    let xml = String::from_utf8_lossy(&xml);
    let (_, rest) = xml.split_once("<dc:title>")?;
    let (title, _) = rest.split_once("</dc:title>")?;
    let mut out = String::new();
    xml_text_lines(format!("<t>{title}</t>").as_bytes(), &mut out);
    let title = out.trim().to_owned();
    (!title.is_empty()).then_some(title)
}

/// Slides, worksheets, speaker notes, headers or footers read from one archive,
/// each kind on its own. Bounds both the name `Vec` and the read loop.
const MAX_NUMBERED_PARTS: usize = 512;

const XLSX_SHEET_PREFIX: &str = "xl/worksheets/sheet";

/// The parts of an office archive that hold its text, in reading order.
fn text_parts<R: Read + Seek>(zip: &ZipArchive<R>, ext: &str) -> Option<Vec<String>> {
    let parts = match ext {
        "docx" => {
            let mut parts = vec!["word/document.xml".to_string()];
            parts.extend(numbered_parts(zip, "word/header"));
            parts.extend(numbered_parts(zip, "word/footer"));
            parts.extend(["word/footnotes.xml".into(), "word/endnotes.xml".into()]);
            parts
        }
        "odt" | "ods" | "odp" => vec!["content.xml".to_string()],
        // Most strings sit in the shared table; a sheet written by a streaming
        // writer holds its own.
        "xlsx" => std::iter::once("xl/sharedStrings.xml".to_string())
            .chain(numbered_parts(zip, XLSX_SHEET_PREFIX))
            .collect(),
        // Numeric order, the same order `for_each_pptx_slide` reads them in: a
        // deck's text and its page numbers must describe the same slides. The
        // speaker notes follow, outside any slide's page.
        "pptx" => {
            let mut parts = slide_names(zip);
            parts.extend(numbered_parts(zip, "ppt/notesSlides/notesSlide"));
            parts
        }
        _ => return None,
    };
    Some(parts)
}

/// The slides of a pptx, in the order a person sees them.
pub(super) fn slide_names<R: Read + Seek>(zip: &ZipArchive<R>) -> Vec<String> {
    numbered_parts(zip, "ppt/slides/slide")
}

/// The parts named `{prefix}N.xml`, in the order of N, at most
/// [`MAX_NUMBERED_PARTS`].
fn numbered_parts<R: Read + Seek>(zip: &ZipArchive<R>, prefix: &str) -> Vec<String> {
    // A name the archive cannot decode is no part of ours: they are ASCII.
    let mut names: Vec<String> = zip
        .file_names()
        .filter_map(Result::ok)
        .filter(|n| n.starts_with(prefix) && n.ends_with(".xml"))
        .map(String::from)
        .collect();
    // Numerically: `slide10.xml` sorts before `slide2.xml` as text.
    names.sort_by_key(|n| {
        n.trim_start_matches(prefix)
            .trim_end_matches(".xml")
            .parse::<u32>()
            .unwrap_or(0)
    });
    names.truncate(MAX_NUMBERED_PARTS);
    names
}

/// Hand each pptx slide's text to `on_page`, one slide at a time.
pub(super) fn for_each_pptx_slide(path: &Path, on_page: &mut dyn FnMut(&str)) {
    let cap = max_extract_bytes();
    let Some(mut zip) = open_archive(path) else {
        return;
    };
    let names = slide_names(&zip);
    let mut budget = cap.saturating_mul(ARCHIVE_MARKUP_CAPS);
    let mut text = String::new();
    for name in names {
        // Every slide is announced, readable or not: the caller counts these
        // calls to number the pages, and skipping one would move every slide
        // after it up by one.
        text.clear();
        if let Ok(entry) = zip_entry(&mut zip, &name)
            && let Some(xml) = read_part(entry, cap, &mut budget)
        {
            xml_text_lines(&xml, &mut text);
        }
        on_page(&text);
    }
}

/// Split an OOXML/ODF body part into pages using the layout page-break markers the
/// authoring app cached at last save (`w:lastRenderedPageBreak`, `text:soft-page-break`)
/// plus explicit `w:br w:type="page"`. No rendering.
///
/// Returns whether the document declared any break at all: without one there is
/// no page layout to report, which is not the same as a document of one page.
pub(super) fn for_each_office_page(
    path: &Path,
    part: &str,
    break_tag: &str,
    on_page: &mut dyn FnMut(&str),
) -> bool {
    let Some(xml) = zip_entry_bytes(path, part) else {
        return false;
    };
    let mut page = String::new();
    if office_xml_pages(&xml, Some(break_tag), &mut page, on_page) == 0 {
        return false;
    }
    on_page(&page);
    true
}

/// True if `e` is a cached page-break marker or an explicit `w:br w:type="page"`.
fn is_page_break(e: &BytesStart, break_tag: &str) -> bool {
    let name = e.name();
    if name.as_ref() == break_tag {
        return true;
    }
    if name.as_ref() == "w:br" {
        return attributes(e).any(|a| a.key.as_ref() == "w:type" && a.value.as_ref() == "page");
    }
    false
}

/// Text of an OOXML/ODF part as the document lays it out: a line per paragraph or
/// heading, line breaks and tabs kept, and the runs of a paragraph joined as
/// written: Word splits words across runs, so a space between runs would break
/// them. Character and predefined entity references are decoded. Field codes,
/// text deleted under change tracking, comments and the phonetic readings of a
/// spreadsheet's strings are not the document's text.
pub fn xml_text_lines(xml: &[u8], out: &mut String) {
    office_xml_pages(xml, None, out, &mut |_| {});
}

/// [`xml_text_lines`], cut into pages at `break_tag` and at `w:br w:type="page"`
/// when a tag is given: `on_page` gets the text of each page before a break, and
/// `page` keeps the text after the last one. Returns how many breaks there were.
fn office_xml_pages(
    xml: &[u8],
    break_tag: Option<&str>,
    page: &mut String,
    on_page: &mut dyn FnMut(&str),
) -> usize {
    let hidden = |name: &str| matches!(name, "instrText" | "delText" | "annotation" | "rPh");
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    let mut hidden_depth = 0usize;
    let mut breaks = 0;
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if hidden(e.local_name().as_ref()) => hidden_depth += 1,
            Ok(Event::End(e)) if hidden(e.local_name().as_ref()) => {
                hidden_depth = hidden_depth.saturating_sub(1)
            }
            Ok(
                Event::Text(_)
                | Event::GeneralRef(_)
                | Event::Start(_)
                | Event::End(_)
                | Event::Empty(_),
            ) if hidden_depth > 0 => {}
            Ok(Event::Empty(e) | Event::Start(e))
                if break_tag.is_some_and(|tag| is_page_break(&e, tag)) =>
            {
                breaks += 1;
                on_page(page);
                page.clear();
            }
            Ok(e @ (Event::Text(_) | Event::GeneralRef(_))) => push_xml_text(&e, page),
            Ok(e @ (Event::Start(_) | Event::End(_) | Event::Empty(_))) => {
                // An opening only separates what came before it from what it holds.
                if let Some(mark) = layout_char(&e)
                    && (!matches!(e, Event::Start(_))
                        || !page.is_empty() && !page.ends_with(char::is_whitespace))
                {
                    page.push(mark);
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    breaks
}

/// The character an element stands for in the laid-out text: a line, a tab, a
/// space or a hyphen. Matched without the prefix, which writers choose freely
/// (`x:si`, `w:p`, `a:br`).
fn layout_char(event: &Event<'_>) -> Option<char> {
    match event {
        // A note, a text box or a paragraph inside another paragraph.
        Event::Start(e) => match e.local_name().as_ref() {
            "p" | "h" => Some('\n'),
            "note" | "txbxContent" | "text-box" => Some(' '),
            _ => None,
        },
        Event::End(e) => match e.local_name().as_ref() {
            // `si` is one string of a spreadsheet's shared string table.
            "p" | "h" | "si" | "br" | "cr" | "line-break" => Some('\n'),
            "tc" | "table-cell" => Some('\t'),
            _ => None,
        },
        Event::Empty(e) => match e.local_name().as_ref() {
            "br" | "cr" | "line-break" | "p" | "h" => Some('\n'),
            "tab" => Some('\t'),
            "s" => Some(' '),
            "noBreakHyphen" => Some('-'),
            _ => None,
        },
        _ => None,
    }
}

/// The strings a worksheet holds itself (inline strings, text results of
/// formulas), a tab after each cell and a line per row. Element names are
/// matched without the prefix some writers add (`x:c`).
fn xlsx_sheet_text(xml: &[u8], out: &mut String) {
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buf = Vec::new();
    // The open cell's type says it holds a string of its own.
    let mut text_cell = false;
    // Inside that string's `<t>` or `<v>`.
    let mut reading = false;
    let mut phonetic_depth = 0usize;
    let mut cell_start = out.len();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "c" => {
                    text_cell = attributes(&e).any(|a| {
                        a.key.local_name().as_ref() == "t"
                            && matches!(a.value.as_ref(), "inlineStr" | "str")
                    });
                    cell_start = out.len();
                }
                "rPh" => phonetic_depth += 1,
                "t" | "v" => reading = text_cell && phonetic_depth == 0,
                _ => {}
            },
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "c" => {
                    if out.len() > cell_start {
                        out.push('\t');
                    }
                    text_cell = false;
                }
                "row" => {
                    if out.ends_with('\t') {
                        out.pop();
                        out.push('\n');
                    }
                }
                "rPh" => phonetic_depth = phonetic_depth.saturating_sub(1),
                "t" | "v" => reading = false,
                _ => {}
            },
            Ok(e @ (Event::Text(_) | Event::GeneralRef(_))) if reading => push_xml_text(&e, out),
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
}
