//! HTML as text: what web pages, EPUB chapters and mail parts are indexed as, and the
//! title and first heading of a page.
//!
//! Markup is matched by bytes with ASCII case ignored. Every byte looked for is ASCII,
//! so each position found is a char boundary.

/// The text of the first `name` element, on one line.
pub(super) fn html_element(html: &str, name: &str) -> Option<String> {
    let bytes = html.as_bytes();
    let open =
        memchr::memchr_iter(b'<', bytes).find(|&at| is_named(&bytes[at + 1..], name.as_bytes()))?;
    let start = open + memchr::memchr(b'>', &bytes[open..])? + 1;
    let end = start + content_length(&bytes[start..], name.as_bytes())?;
    let content = &html[start..end];
    let text = if name == "title" {
        decode_entities(content.to_owned())
    } else {
        html_text(content)
    };
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

/// `name` is lowercase. Any element not listed separates words.
fn is_inline_element(name: &[u8]) -> bool {
    matches!(
        name,
        b"a" | b"abbr"
            | b"b"
            | b"bdi"
            | b"bdo"
            | b"cite"
            | b"code"
            | b"data"
            | b"dfn"
            | b"em"
            | b"font"
            | b"i"
            | b"kbd"
            | b"mark"
            | b"q"
            | b"s"
            | b"samp"
            | b"small"
            | b"span"
            | b"strong"
            | b"sub"
            | b"sup"
            | b"time"
            | b"u"
            | b"var"
            | b"wbr"
    )
}

fn separates_words(tag: &[u8]) -> bool {
    let name_start = tag
        .iter()
        .position(|&b| b != b'<' && b != b'/')
        .unwrap_or(tag.len());
    let name = &tag[name_start..];
    let name = &name[..name
        .iter()
        .position(|b| !b.is_ascii_alphanumeric())
        .unwrap_or(name.len())];
    // Longer than every inline element's name.
    let mut lowered = [0u8; 8];
    let inline = name.len() <= lowered.len() && {
        let lowered = &mut lowered[..name.len()];
        lowered.copy_from_slice(name);
        lowered.make_ascii_lowercase();
        is_inline_element(lowered)
    };
    !name.is_empty() && !inline
}

/// Elements that end a line, by lowercase prefix: `<h` also takes `<head>` and `<hr>`.
const BLOCK_TAG_OPENINGS: &[&[u8]] = &[
    b"<p", b"</p", b"<br", b"<div", b"</div", b"<h", b"</h", b"<li", b"<tr", b"<title", b"</title",
];

/// Elements whose content is not text.
const SKIPPED_ELEMENTS: [&[u8]; 2] = [b"script", b"style"];

/// Elements whose content is text up to their closing tag, whatever markup it names.
const PLAIN_TEXT_ELEMENTS: [&[u8]; 2] = [b"title", b"textarea"];

/// Whether `tag`, what follows a `<` or `</`, is of the element `name`: `title-bar` is
/// another element than `title`.
fn is_named(tag: &[u8], name: &[u8]) -> bool {
    tag.get(..name.len())
        .is_some_and(|found| found.eq_ignore_ascii_case(name))
        && tag
            .get(name.len())
            .is_none_or(|&next| next.is_ascii_whitespace() || matches!(next, b'/' | b'>'))
}

/// How far `bytes` go before the closing tag of the element `name`.
fn content_length(bytes: &[u8], name: &[u8]) -> Option<usize> {
    memchr::memchr_iter(b'<', bytes).find(|&at| {
        bytes[at + 1..]
            .strip_prefix(b"/")
            .is_some_and(|tag| is_named(tag, name))
    })
}

/// Past the `-->` or `--!>` of the comment opened at `open`, whose dashes `<!--` may
/// share; the end of the page when nothing closes it.
fn comment_end(bytes: &[u8], open: usize) -> usize {
    let dashes = open + 2;
    memchr::memchr_iter(b'>', &bytes[dashes..])
        .map(|i| dashes + i)
        .find(|&end| {
            let inside = &bytes[dashes..end];
            inside.ends_with(b"--") || (inside.len() > 4 && inside.ends_with(b"--!"))
        })
        .map_or(bytes.len(), |end| end + 1)
}

/// The first byte of `needle` must have no case: a byte search on it finds every
/// candidate.
fn find_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    memchr::memchr_iter(needle[0], haystack).find(|&at| {
        haystack
            .get(at..at + needle.len())
            .is_some_and(|found| found.eq_ignore_ascii_case(needle))
    })
}

/// The readable text of a page: scripts and styles dropped, `alt` and `title` text
/// kept, block elements as line breaks, entities decoded.
pub fn html_text(html: &str) -> String {
    let bytes = html.as_bytes();
    // The text is cut from the page, so its length nearly always fits.
    let mut out = String::with_capacity(html.len());
    let mut at = 0;
    // Set once a search to the end of the page found no closing tag: another from every
    // later opener would make the scan quadratic.
    let mut plain_unclosed = [false; PLAIN_TEXT_ELEMENTS.len()];
    while let Some(open) = memchr::memchr(b'<', &bytes[at..]).map(|i| at + i) {
        // Any other `<` is text, as in `a < b`.
        let is_markup = bytes
            .get(open + 1)
            .is_some_and(|&next| next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?'));
        if !is_markup {
            out.push_str(&html[at..=open]);
            at = open + 1;
            continue;
        }
        out.push_str(&html[at..open]);
        if bytes[open..].starts_with(b"<!--") {
            at = comment_end(bytes, open);
            continue;
        }
        let tag_end = memchr::memchr(b'>', &bytes[open..]).map_or(html.len(), |i| open + i + 1);
        let tag = &bytes[open..tag_end];
        // Every opening compared fits in these bytes, and the NUL padding of a shorter
        // tag matches none of them.
        let mut head = [0u8; 8];
        let head_len = tag.len().min(head.len());
        head[..head_len].copy_from_slice(&tag[..head_len]);
        head.make_ascii_lowercase();
        // An unclosed script or style runs to the end, as in a browser.
        let skip_to = SKIPPED_ELEMENTS
            .iter()
            .find(|name| is_named(&tag[1..], name))
            .map(|name| {
                content_length(&bytes[tag_end..], name)
                    .map_or(html.len(), |length| tag_end + length)
            });
        let block = BLOCK_TAG_OPENINGS
            .iter()
            .any(|opening| head.starts_with(opening));
        push_described_text(&html[open..tag_end], &mut out);
        if block {
            out.push('\n');
        } else if skip_to.is_none() && separates_words(tag) {
            out.push(' ');
        }
        at = skip_to.unwrap_or(tag_end);
        for (name, unclosed) in PLAIN_TEXT_ELEMENTS.iter().zip(&mut plain_unclosed) {
            // XHTML closes an empty one in its own tag.
            if *unclosed || !is_named(&tag[1..], name) || tag.ends_with(b"/>") {
                continue;
            }
            match content_length(&bytes[tag_end..], name) {
                Some(length) => {
                    at = tag_end + length;
                    out.push_str(&html[tag_end..at]);
                }
                None => *unclosed = true,
            }
        }
    }
    out.push_str(&html[at..]);
    decode_entities(out)
}

/// Appends the quoted `alt` and `title` of `tag`, each between spaces.
fn push_described_text(tag: &str, out: &mut String) {
    for attribute in [&b" alt="[..], b" title="] {
        let Some(found) = find_ignore_ascii_case(tag.as_bytes(), attribute) else {
            continue;
        };
        let value = &tag[found + attribute.len()..];
        if let Some(&quote @ (b'"' | b'\'')) = value.as_bytes().first()
            && let Some(len) = memchr::memchr(quote, &value.as_bytes()[1..])
        {
            out.push(' ');
            out.push_str(&value[1..=len]);
            out.push(' ');
        }
    }
}

/// Decodes named and numeric references; the `;` of a number may be missing. Text
/// without an `&` is returned as it is.
pub(super) fn decode_entities(text: String) -> String {
    let Some(first) = memchr::memchr(b'&', text.as_bytes()) else {
        return text;
    };
    let mut out = String::with_capacity(text.len());
    out.push_str(&text[..first]);
    let mut rest = &text[first..];
    while let Some(at) = memchr::memchr(b'&', rest.as_bytes()) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some((c, after)) = rest.strip_prefix("&#").and_then(numeric_reference) {
            out.push(c);
            rest = after;
            continue;
        }
        // Only as far as the longest HTML5 name: a search to the end for every `&` is
        // quadratic. `;` is ASCII, so its index is a char boundary.
        let entity = rest.as_bytes()[1..]
            .iter()
            .take(33)
            .position(|&b| b == b';')
            .map(|end| &rest[1..=end]);
        match entity {
            Some(entity) if push_entity(entity, &mut out) => rest = &rest[entity.len() + 2..],
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Pages written in Windows-1252 number its characters by byte, and HTML reads 0x80 to
/// 0x9F that way.
fn windows_1252_reference(code: u32) -> u32 {
    const FROM_0X80: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160,
        0x2039, 0x0152, 0x8D, 0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013,
        0x2014, 0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0x9D, 0x017E, 0x0178,
    ];
    code.checked_sub(0x80)
        .and_then(|at| FROM_0X80.get(at as usize))
        .map_or(code, |&mapped| u32::from(mapped))
}

/// The character whose digits open `number`, and the text after them and their `;`.
fn numeric_reference(number: &str) -> Option<(char, &str)> {
    let (digits, radix) = match number.strip_prefix(['x', 'X']) {
        Some(hex) => (hex, 16),
        None => (number, 10),
    };
    let length = digits
        .find(|c: char| !c.is_digit(radix))
        .unwrap_or(digits.len());
    let (digits, after) = digits.split_at(length);
    if digits.is_empty() {
        return None;
    }
    // HTML reads NUL, a surrogate and a number past Unicode as U+FFFD.
    let c = u32::from_str_radix(digits, radix)
        .ok()
        .map(windows_1252_reference)
        .filter(|&code| code != 0)
        .and_then(char::from_u32)
        .unwrap_or(char::REPLACEMENT_CHARACTER);
    Some((c, after.trim_prefix(';')))
}

/// `entity` is the name between `&` and `;`. Returns false and pushes nothing when it
/// is unknown.
fn push_entity(entity: &str, out: &mut String) -> bool {
    if entity == "nbsp" {
        out.push(' ');
        return true;
    }
    let Some(text) = quick_xml::escape::resolve_html5_entity(entity) else {
        return false;
    };
    out.push_str(text);
    true
}
