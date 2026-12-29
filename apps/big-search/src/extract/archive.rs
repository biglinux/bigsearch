//! The ZIP archives and XML parts that office documents and EPUB books are made
//! of, read within caps: every size in them is the document's own claim.
use super::{exceeds_cap, max_extract_bytes};
use crate::regular_file::{self, OpenedFile};
use crate::settings::office_max_input_bytes;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesStart, Event};
use std::io::{BufReader, Read, Seek};
use std::path::Path;
use zip::ZipArchive;

/// Entries an office archive may declare before we refuse it. Generous against
/// real documents (a heavy pptx is a few hundred), tight against a bomb.
pub(super) const MAX_ZIP_ENTRIES: usize = 4_096;

/// Markup read from one office archive, in extraction caps.
pub(super) const ARCHIVE_MARKUP_CAPS: usize = 4;

/// An office or EPUB archive, refused past [`MAX_ZIP_ENTRIES`]. `ZipArchive::new`
/// has read every entry by then: the cap bounds the work on the parts, and the
/// size of `reader` bounds the list itself.
#[expect(
    clippy::disallowed_methods,
    reason = "the owner of opening an archive with its entry cap"
)]
pub(super) fn capped_zip<R: Read + Seek>(reader: R) -> Option<ZipArchive<R>> {
    let zip = ZipArchive::new(reader).ok()?;
    (zip.len() <= MAX_ZIP_ENTRIES).then_some(zip)
}

/// The archive at `path`, within the input cap, as [`capped_zip`] accepts it.
pub(super) fn open_archive(path: &Path) -> Option<ZipArchive<BufReader<OpenedFile>>> {
    if exceeds_cap(path, office_max_input_bytes()) {
        return None;
    }
    capped_zip(BufReader::new(regular_file::open(path)?))
}

/// Entry `name` of `zip`, matched on the bytes it is stored under, so that a
/// missing name costs one hash lookup: on a miss, `ZipArchive::by_name`
/// decodes every entry's name, which a crafted archive would repeat for each
/// name its manifest asks for.
pub(super) fn zip_entry<'a, R: Read + Seek>(
    zip: &'a mut ZipArchive<R>,
    name: &str,
) -> zip::result::ZipResult<zip::read::ZipFile<'a, R>> {
    let index = zip
        .index_for_name_raw(name.as_bytes())
        .ok_or(zip::result::ZipError::FileNotFound)?;
    zip.by_index(index)
}

/// The first `cap` bytes of `entry`, fewer when `budget` holds less, or `None`
/// when it is damaged. `budget` pays for what the part yields, and for its
/// compressed size when that is more: blocks that inflate to nothing take as
/// long to read.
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

/// Bytes of a zip entry (capped), or `None`.
pub(super) fn zip_entry_bytes(path: &Path, name: &str) -> Option<Vec<u8>> {
    let cap = max_extract_bytes();
    let mut zip = open_archive(path)?;
    let mut entry = zip_entry(&mut zip, name).ok()?;
    let mut xml = Vec::new();
    entry.by_ref().take(cap as u64).read_to_end(&mut xml).ok()?;
    Some(xml)
}

/// The attributes of an element that read well. A repeated name is not looked
/// for: telling it costs a comparison with every name before it, minutes of a
/// CPU for a crafted element.
#[expect(
    clippy::disallowed_methods,
    reason = "the owner of reading attributes without that check"
)]
pub(super) fn attributes<'a>(element: &'a BytesStart<'_>) -> impl Iterator<Item = Attribute<'a>> {
    let mut attributes = element.attributes();
    attributes.with_checks(false);
    attributes.flatten()
}

/// The text of a text event or an entity reference, appended as written.
///
/// quick-xml reports `&amp;` and `&#243;` as events of their own, between the
/// text around them. The reader stops at bytes that are not valid UTF-8; an
/// office part is UTF-8 by specification, so only a damaged file loses the text
/// after the damage.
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
