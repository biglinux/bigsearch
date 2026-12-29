//! Text of PDF documents, through poppler's `pdftotext`: faster and lighter than
//! the PDF libraries written in Rust.
use super::external::run_capped;
use super::{exceeds_cap, lossy_utf8, max_extract_bytes, within_cap};
use std::path::Path;

/// Extract PDF text with `pdftotext -q -- <path> -`, no shell. Stdout is read
/// with a hard cap, never buffered whole, so a pathological text layer cannot
/// spike memory. `BIG_SEARCH_PDF_MAX_MB` optionally skips large inputs.
pub(super) fn read(path: &Path) -> Option<String> {
    within_cap(lossy_utf8(pdftotext_capped(
        path,
        max_extract_bytes(),
        &[],
    )?))
}

/// Pages read to describe a PDF. Its title, kind and date are in its opening,
/// where ten pages answer as well as the whole text and a long book costs no
/// more than a short one; past them, a signature on its last pages ("Goiânia,
/// 06 de janeiro de 2026") can carry the date.
const DESCRIBED_PAGES: u32 = 10;
const CLOSING_PAGES: u32 = 2;

/// The opening pages of a PDF, as [`read`] reads the whole, plus the title
/// it declares in its metadata, from the same `pdftotext` run: `-htmlmeta` puts
/// the metadata in an HTML head (escaped) and the text, unchanged, in a `<pre>`.
pub(super) fn read_titled(path: &Path) -> Option<(String, Option<String>)> {
    let cap = max_extract_bytes();
    let opening = DESCRIBED_PAGES.to_string();
    let bytes = pdftotext_capped(path, cap, &["-htmlmeta", "-l", &opening])?;
    let html = String::from_utf8_lossy(&bytes);
    let (title, body) = split_html_meta(&html);
    let mut text = body.to_owned();
    // pdftotext ends every page with a form feed: as many as the pages read
    // means there may be more, and only then is the page count worth a process.
    let read = u32::try_from(text.matches('\u{000C}').count()).unwrap_or(u32::MAX);
    if read >= DESCRIBED_PAGES
        && let Some(pages) = page_count(path)
        && pages > DESCRIBED_PAGES
    {
        let first = (pages - CLOSING_PAGES + 1)
            .max(DESCRIBED_PAGES + 1)
            .to_string();
        let last = pages.to_string();
        if let Some(closing) = pdftotext_capped(path, cap, &["-f", &first, "-l", &last]) {
            text.push_str(&String::from_utf8_lossy(&closing));
        }
    }
    Some((within_cap(text)?, title))
}

/// The number of pages `pdfinfo` reports.
fn page_count(path: &Path) -> Option<u32> {
    let report = run_capped("pdfinfo", path, 64 * 1024, &[])?;
    String::from_utf8_lossy(&report)
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|n| n.trim().parse().ok())
}

/// Page 1 as `pdftotext -bbox-layout` lays it out: XHTML with a box for every
/// line and word, from which `prominent` reads type sizes. Capped like the text.
pub(super) fn first_page_layout(path: &Path) -> Option<Vec<u8>> {
    let cap = max_extract_bytes();
    pdftotext_capped(path, cap, &["-f", "1", "-l", "1", "-bbox-layout"])
}

/// The metadata title and the text of `pdftotext -htmlmeta` output.
fn split_html_meta(html: &str) -> (Option<String>, &str) {
    let title = html
        .split_once("<title>")
        .and_then(|(_, rest)| rest.split_once("</title>"))
        .map(|(title, _)| unescape_html(title.trim()))
        .filter(|title| !title.is_empty());
    // The text may itself contain "</pre>": the block ends at the last one, or
    // at the end of the output when the cap cut it short.
    let body = html.split_once("<pre>\n").map_or("", |(_, rest)| {
        rest.rfind("</pre>").map_or(rest, |end| &rest[..end])
    });
    (title, body)
}

/// The five entities `pdftotext -htmlmeta` writes in metadata values.
fn unescape_html(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

fn pdftotext_capped(path: &Path, max_bytes: usize, options: &[&str]) -> Option<Vec<u8>> {
    if exceeds_cap(path, crate::settings::pdf_max_input_bytes()) {
        return None;
    }
    run_capped("pdftotext", path, max_bytes, options)
}

/// Full PDF text split into pages by the form-feed pdftotext emits per page.
/// Hand each page's text to `on_page`, one page at a time.
///
/// `pdftotext` separates pages with a form feed, so the pages are slices of the
/// one buffer it produced. Nothing is copied per page: a 3000-page document used
/// to become a `String` of the whole text and then a `String` per page on top of
/// it, for an answer that is a handful of page numbers.
pub(super) fn for_each_page(path: &Path, on_page: &mut dyn FnMut(&str)) {
    let cap = max_extract_bytes();
    let Some(bytes) = pdftotext_capped(path, cap, &[]) else {
        return;
    };
    for page in String::from_utf8_lossy(&bytes).split('\u{000C}') {
        on_page(page);
    }
}

#[cfg(test)]
mod tests {
    use super::split_html_meta;

    /// The title is escaped in the HTML head; the text in `<pre>` is not.
    #[test]
    fn htmlmeta_splits_title_and_text() {
        let html = "<html><head>\n<title>Fish &amp; chips: &lt;a&gt; &quot;study&quot;</title>\n</head>\n<body>\n<pre>\nA & B </pre> C\n</pre>\n</body>\n</html>\n";
        let (title, body) = split_html_meta(html);
        assert_eq!(title.as_deref(), Some("Fish & chips: <a> \"study\""));
        assert_eq!(body, "A & B </pre> C\n");
        // No title, and output cut by the cap before the block closed.
        let (title, body) = split_html_meta("<head>\n<title></title>\n</head>\n<pre>\ncut sho");
        assert_eq!((title, body), (None, "cut sho"));
    }
}
