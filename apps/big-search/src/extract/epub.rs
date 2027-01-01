//! EPUB text: `META-INF/container.xml` names the package document, whose manifest maps
//! ids to files and whose spine orders them. Each chapter is XHTML, read by
//! [`super::html_text`].
use super::archive::{
    ARCHIVE_MARKUP_CAPS, attributes, open_archive, push_xml_text, read_part, zip_entry,
};
use super::{decode_entities, html_text, lossy_utf8, max_extract_bytes, within_cap};
use std::path::Path;

/// Bounds the spine of a crafted book.
pub(super) const MAX_EPUB_PARTS: usize = 2_000;

/// The chapters' text in reading order, and the book's `dc:title`.
pub(super) fn read_epub(path: &Path) -> Option<(String, Option<String>)> {
    let mut zip = open_archive(path)?;
    let cap = max_extract_bytes();
    // Bounds what the whole book inflates, damaged parts included: chapters of markup
    // alone yield no text, so the output cap never stops them.
    let mut inflate_budget = cap.saturating_mul(ARCHIVE_MARKUP_CAPS);
    let mut part = |name: &str| -> Option<String> {
        let entry = zip_entry(&mut zip, name).ok()?;
        read_part(entry, cap, &mut inflate_budget).map(lossy_utf8)
    };
    let container = part("META-INF/container.xml")?;
    let opf_path = epub_package(container.as_bytes())?;
    let opf = part(&opf_path)?;
    let base = opf_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let (title, spine) = epub_spine(opf.as_bytes());
    let mut text = String::new();
    let mut seen = std::collections::HashSet::new();
    for href in &spine {
        let name = entry_name(base, href);
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(chapter) = part(&name) {
            text.push_str(&html_text(&chapter));
            text.push('\n');
        }
        if text.len() >= cap {
            break;
        }
    }
    Some((within_cap(text)?, title))
}

fn local_name(e: &quick_xml::events::BytesStart<'_>) -> String {
    e.local_name().as_ref().to_owned()
}

fn xml_attribute(e: &quick_xml::events::BytesStart<'_>, name: &str) -> Option<String> {
    attributes(e)
        .find(|a| a.key.local_name().as_ref() == name)
        .map(|a| decode_entities(a.value.into_owned()))
}

fn epub_package(container: &[u8]) -> Option<String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(container);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) if local_name(&e) == "rootfile" => {
                return xml_attribute(&e, "full-path");
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
        buf.clear();
    }
}

/// The `dc:title` and the chapter files in reading order: at most [`MAX_EPUB_PARTS`],
/// each manifest item once.
pub(super) fn epub_spine(opf: &[u8]) -> (Option<String>, Vec<String>) {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(opf);
    let mut buf = Vec::new();
    let (mut hrefs, mut order) = (std::collections::HashMap::new(), Vec::new());
    let (mut title, mut in_title) = (None::<String>, false);
    let mut title_text = String::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e) | Event::Empty(e)) => match local_name(&e).as_str() {
                "item" => {
                    if let (Some(id), Some(href)) =
                        (xml_attribute(&e, "id"), xml_attribute(&e, "href"))
                    {
                        hrefs.insert(id, href);
                    }
                }
                "itemref" => order.extend(xml_attribute(&e, "idref")),
                "title" if title.is_none() => in_title = true,
                _ => {}
            },
            Ok(e @ (Event::Text(_) | Event::GeneralRef(_))) if in_title => {
                push_xml_text(&e, &mut title_text);
            }
            Ok(Event::End(e)) if in_title && e.local_name().as_ref() == "title" => {
                in_title = false;
                let text = title_text.trim();
                if !text.is_empty() {
                    title = Some(text.to_owned());
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
        buf.clear();
    }
    let spine = order
        .iter()
        .filter_map(|id| hrefs.remove(id))
        .take(MAX_EPUB_PARTS)
        .collect();
    (title, spine)
}

/// The archive entry `href` leads to from the folder `base`. A fragment names a place
/// inside the chapter.
fn entry_name(base: &str, href: &str) -> String {
    let link = href.split_once('#').map_or(href, |(link, _)| link);
    let link = percent_decoded(link);
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(link.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    parts.join("/")
}

fn percent_decoded(href: &str) -> String {
    let bytes = href.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(byte) = href
                .get(i + 1..i + 3)
                .filter(|hex| hex.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    lossy_utf8(out)
}
