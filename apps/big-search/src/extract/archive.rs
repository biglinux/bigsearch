//! The ZIP archives and XML parts of office documents and EPUB books, read within caps:
//! every size in them is the document's own claim.
use super::{exceeds_cap, max_extract_bytes};
use crate::regular_file::{self, OpenedFile};
use crate::settings::office_max_input_bytes;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesStart, Event};
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use zip::ZipArchive;

/// A heavy pptx holds a few hundred entries.
pub(super) const MAX_ZIP_ENTRIES: usize = 4_096;

/// Markup inflated from one archive, in extraction caps: parts of markup alone yield no
/// text, so the output cap never stops them.
pub(super) const ARCHIVE_MARKUP_CAPS: usize = 4;

/// `None` past [`MAX_ZIP_ENTRIES`]. `ZipArchive::new` has read every entry by then: the
/// cap bounds the work on the parts, and the size of `reader` bounds the list itself.
#[expect(
    clippy::disallowed_methods,
    reason = "the owner of opening an archive with its entry cap"
)]
pub(super) fn capped_zip<R: Read + Seek>(reader: R) -> Option<ZipArchive<R>> {
    let zip = ZipArchive::new(reader).ok()?;
    (zip.len() <= MAX_ZIP_ENTRIES).then_some(zip)
}

/// `None` past the office input cap, or when [`capped_zip`] refuses it.
pub(super) fn open_archive(path: &Path) -> Option<ZipArchive<BufReader<OpenedFile>>> {
    if exceeds_cap(path, office_max_input_bytes()) {
        return None;
    }
    capped_zip(BufReader::new(regular_file::open(path)?))
}

/// Matched on the stored bytes, so a miss costs one hash lookup. `ZipArchive::by_name`
/// decodes every entry's name on a miss, which a crafted archive repeats for each name
/// its manifest asks for.
pub(super) fn zip_entry<'a, R: Read + Seek>(
    zip: &'a mut ZipArchive<R>,
    name: &str,
) -> zip::result::ZipResult<zip::read::ZipFile<'a, R>> {
    let index = zip
        .index_for_name_raw(name.as_bytes())
        .ok_or(zip::result::ZipError::FileNotFound)?;
    zip.by_index(index)
}

/// The first `cap` bytes of `entry`, fewer when `budget` holds less; `None` when it is
/// damaged. `budget` pays for the larger of what the part yields and its compressed
/// size, since blocks that inflate to nothing take as long to read.
pub(super) fn read_part<R: Read>(
    mut entry: zip::read::ZipFile<'_, R>,
    cap: usize,
    budget: &mut usize,
) -> Option<Vec<u8>> {
    let limit = cap.min(*budget);
    let mut bytes = Vec::new();
    let read = entry.by_ref().take(limit as u64).read_to_end(&mut bytes);
    let cost = if bytes.len() < limit {
        let compressed = usize::try_from(entry.compressed_size()).unwrap_or(usize::MAX);
        bytes.len().max(compressed)
    } else {
        limit
    };
    *budget = budget.saturating_sub(cost);
    read.ok()?;
    Some(bytes)
}

/// The first bytes of an entry, up to the extraction cap.
pub(super) fn zip_entry_bytes(path: &Path, name: &str) -> Option<Vec<u8>> {
    let cap = max_extract_bytes();
    let mut zip = open_archive(path)?;
    let mut entry = zip_entry(&mut zip, name).ok()?;
    let mut xml = Vec::new();
    entry.by_ref().take(cap as u64).read_to_end(&mut xml).ok()?;
    Some(xml)
}

/// Skips attributes that do not parse. Repeated names are not looked for: quick-xml
/// compares each name with every one before it, minutes of CPU for a crafted element.
#[expect(
    clippy::disallowed_methods,
    reason = "the owner of reading attributes without that check"
)]
pub(super) fn attributes<'a>(element: &'a BytesStart<'_>) -> impl Iterator<Item = Attribute<'a>> {
    let mut attributes = element.attributes();
    attributes.with_checks(false);
    attributes.flatten()
}

/// Appends a text event or an entity reference; quick-xml reports `&amp;` and `&#243;`
/// as events of their own. The reader stops at invalid UTF-8, so a damaged part loses
/// the text after the damage.
pub(super) fn push_xml_text(event: &Event<'_>, out: &mut String) {
    match event {
        Event::Text(t) => out.push_str(t),
        Event::GeneralRef(r) => {
            if let Ok(Some(c)) = r.resolve_char_ref() {
                out.push(c);
            } else {
                out.push_str(match &**r {
                    "amp" => "&",
                    "lt" => "<",
                    "gt" => ">",
                    "quot" => "\"",
                    "apos" => "'",
                    _ => "",
                });
            }
        }
        _ => {}
    }
}
