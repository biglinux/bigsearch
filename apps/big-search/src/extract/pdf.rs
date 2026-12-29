//! Text of PDF documents, through poppler's `pdftotext`. DESIGN.md, section 6, compares
//! it with the PDF libraries.
use super::external::run_capped;
use super::{exceeds_cap, lossy_utf8, max_extract_bytes, within_cap};
use std::path::Path;

pub(super) fn read(path: &Path) -> Option<String> {
    within_cap(lossy_utf8(pdftotext_capped(
        path,
        max_extract_bytes(),
        &[],
    )?))
}

/// A PDF's title, kind and date are in its opening pages; past them, its closing pages
/// can hold the date beside a signature.
const DESCRIBED_PAGES: u32 = 10;
const CLOSING_PAGES: u32 = 2;

/// The opening and closing pages of a PDF and its metadata title, from one run:
/// `-htmlmeta` puts the metadata, escaped, in an HTML head and the text, unchanged, in
/// a `<pre>`.
pub(super) fn read_titled(path: &Path) -> Option<(String, Option<String>)> {
    let cap = max_extract_bytes();
    let opening = DESCRIBED_PAGES.to_string();
    let bytes = pdftotext_capped(path, cap, &["-htmlmeta", "-l", &opening])?;
    let html = String::from_utf8_lossy(&bytes);
    let (title, body) = split_html_meta(&html);
    let mut text = body.to_owned();
    // `pdftotext` ends every page with a form feed. Only when it read as many as asked
    // can there be more, and `pdfinfo` costs a process.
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

fn page_count(path: &Path) -> Option<u32> {
    let report = run_capped("pdfinfo", path, 64 * 1024, &[])?;
    String::from_utf8_lossy(&report)
        .lines()
        .find_map(|line| line.strip_prefix("Pages:"))
        .and_then(|n| n.trim().parse().ok())
}

/// Page 1 as XHTML with a box for every line and word, from which `prominent` reads
/// type sizes.
pub(super) fn first_page_layout(path: &Path) -> Option<Vec<u8>> {
    let cap = max_extract_bytes();
    pdftotext_capped(path, cap, &["-f", "1", "-l", "1", "-bbox-layout"])
}

fn split_html_meta(html: &str) -> (Option<String>, &str) {
    let title = html
        .split_once("<title>")
        .and_then(|(_, rest)| rest.split_once("</title>"))
        .map(|(title, _)| unescape_html(title.trim()))
        .filter(|title| !title.is_empty());
    // The text may contain "</pre>": the block ends at the last one, or at the end of
    // an output the cap cut.
    let body = html.split_once("<pre>\n").map_or("", |(_, rest)| {
        rest.rfind("</pre>").map_or(rest, |end| &rest[..end])
    });
    (title, body)
}

/// Undoes the five entities `-htmlmeta` writes in metadata values.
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

/// `pdftotext` ends each page with a form feed; the pages are slices of its one buffer.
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

    #[test]
    fn htmlmeta_splits_title_and_text() {
        let html = "<html><head>\n<title>Fish &amp; chips: &lt;a&gt; &quot;study&quot;</title>\n</head>\n<body>\n<pre>\nA & B </pre> C\n</pre>\n</body>\n</html>\n";
        let (title, body) = split_html_meta(html);
        assert_eq!(title.as_deref(), Some("Fish & chips: <a> \"study\""));
        assert_eq!(body, "A & B </pre> C\n");
        // Output cut by the cap before the block closed.
        let (title, body) = split_html_meta("<head>\n<title></title>\n</head>\n<pre>\ncut sho");
        assert_eq!((title, body), (None, "cut sho"));
    }
}
