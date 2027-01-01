//! An e-mail message saved as a file (`.eml`, RFC 5322 with MIME). Its text is the
//! Subject, From, To and Date headers as lines, then the plain-text part of the body,
//! or the HTML part read as text. Attachments are left out.
use super::decode::{undeclared, windows_1252};
use super::lossy_utf8;

/// Nested `multipart/*` levels read, against a message built to recurse.
const MAX_DEPTH: usize = 6;

/// The label written in the text, and the header it comes from.
const INDEXED_HEADERS: [(&str, &str); 4] = [
    ("Subject", "subject"),
    ("From", "from"),
    ("To", "to"),
    ("Date", "date"),
];

/// The text of a message and its subject. The message is split as Latin-1, one
/// character per byte with nothing lost, and each body is then decoded by its own
/// charset.
pub fn mail_text(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let message: String = bytes.iter().map(|&b| char::from(b)).collect();
    let message = message.replace("\r\n", "\n");
    let (headers, body) = split_message(&message);
    let header =
        |name: &str| header_value(headers, name).map(|v| decode_words(&undeclared(bytes_of(&v))));
    let subject = header("subject").filter(|s| !s.trim().is_empty());
    let mut text = String::new();
    for (label, name) in INDEXED_HEADERS {
        if let Some(value) = header(name).filter(|value| !value.trim().is_empty()) {
            text.push_str(&format!("{label}: {}\n", value.trim()));
        }
    }
    text.push('\n');
    text.push_str(&body_text(headers, body, 0).unwrap_or_default());
    (!text.trim().is_empty()).then_some((text, subject))
}

fn split_message(message: &str) -> (&str, &str) {
    message.split_once("\n\n").unwrap_or((message, ""))
}

/// Folded lines are joined with a space.
fn header_value(headers: &str, name: &str) -> Option<String> {
    let mut value: Option<String> = None;
    for line in headers.lines() {
        if line.starts_with([' ', '\t']) {
            if let Some(v) = value.as_mut() {
                v.push(' ');
                v.push_str(line.trim());
            }
            continue;
        }
        if value.is_some() {
            break;
        }
        if let Some((key, rest)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case(name)
        {
            value = Some(rest.trim().to_owned());
        }
    }
    value
}

/// `boundary` of `multipart/mixed; boundary="x"`.
fn parameter(value: &str, name: &str) -> Option<String> {
    value.split(';').skip(1).find_map(|part| {
        let (key, v) = part.split_once('=')?;
        key.trim()
            .eq_ignore_ascii_case(name)
            .then(|| v.trim().trim_matches('"').to_owned())
    })
}

fn body_text(headers: &str, body: &str, depth: usize) -> Option<String> {
    let content_type = header_value(headers, "content-type").unwrap_or_else(|| "text/plain".into());
    let kind = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let disposition = header_value(headers, "content-disposition").unwrap_or_default();
    if disposition
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("attachment")
    {
        return None;
    }
    if kind.starts_with("multipart/") {
        return multipart_text(&kind, &content_type, body, depth);
    }
    if kind != "text/plain" && kind != "text/html" {
        return None;
    }
    let encoding = header_value(headers, "content-transfer-encoding")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let raw = match encoding.trim() {
        "base64" => base64(body),
        "quoted-printable" => quoted_printable(&bytes_of(body)),
        _ => bytes_of(body),
    };
    let text = decode_charset(
        raw,
        &parameter(&content_type, "charset").unwrap_or_default(),
    );
    Some(if kind == "text/html" {
        super::html_text(&text)
    } else {
        text
    })
}

/// One part of a `multipart/alternative`, every readable part of any other kind.
fn multipart_text(kind: &str, content_type: &str, body: &str, depth: usize) -> Option<String> {
    if depth == MAX_DEPTH {
        return None;
    }
    let boundary = parameter(content_type, "boundary")?;
    let delimiter = format!("--{boundary}");
    let parts: Vec<(&str, &str)> = body
        .split(delimiter.as_str())
        .skip(1)
        .take_while(|part| !part.starts_with("--"))
        .map(|part| {
            let part = part.trim_prefix('\n');
            // A part without headers opens with the empty line that ends them.
            part.strip_prefix('\n')
                .map_or_else(|| split_message(part), |body| ("", body))
        })
        .collect();
    // An alternative's plain text and its HTML say the same: keep one.
    let plain = parts
        .iter()
        .find(|(h, _)| content_kind(h) == "text/plain")
        .and_then(|(h, b)| body_text(h, b, depth + 1));
    if kind == "multipart/alternative" {
        return plain.or_else(|| parts.iter().find_map(|(h, b)| body_text(h, b, depth + 1)));
    }
    let texts: Vec<String> = parts
        .iter()
        .filter_map(|(h, b)| body_text(h, b, depth + 1))
        .collect();
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

fn content_kind(headers: &str) -> String {
    header_value(headers, "content-type")
        .unwrap_or_else(|| "text/plain".into())
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn bytes_of(latin1: &str) -> Vec<u8> {
    latin1
        .chars()
        .map(|c| u8::try_from(u32::from(c)).unwrap_or(b'?'))
        .collect()
}

/// Text of a charset this does not read keeps its ASCII words.
fn decode_charset(bytes: Vec<u8>, charset: &str) -> String {
    let charset = charset.to_ascii_lowercase();
    if charset.ends_with("8859-15") {
        bytes.into_iter().map(latin_9).collect()
    } else if ["8859-1", "1252", "latin1"]
        .iter()
        .any(|western| charset.ends_with(western))
    {
        bytes.into_iter().map(windows_1252).collect()
    } else if ["", "us-ascii", "utf-8"].contains(&charset.as_str()) {
        undeclared(bytes)
    } else {
        lossy_utf8(bytes)
    }
}

/// ISO 8859-15: Latin-1 with eight signs replaced by the euro and letters.
fn latin_9(byte: u8) -> char {
    match byte {
        0xA4 => '€',
        0xA6 => 'Š',
        0xA8 => 'š',
        0xB4 => 'Ž',
        0xB8 => 'ž',
        0xBC => 'Œ',
        0xBD => 'œ',
        0xBE => 'Ÿ',
        _ => windows_1252(byte),
    }
}

/// RFC 2047 allows 75 characters, but some mailers write a whole subject as one word,
/// and RFC 5322 ends a line at 998. The limit keeps each search for `?=` local, so a
/// header of unterminated `=?` costs linear time.
const MAX_ENCODED_WORD: usize = 998;

/// RFC 2047 encoded words: `=?UTF-8?B?w4l…?=`, `=?iso-8859-1?Q?Ol=E1?=`.
fn decode_words(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    let mut after_word = false;
    while let Some(start) = rest.find("=?") {
        let decoded = (|| {
            let end = rest.floor_char_boundary(start + MAX_ENCODED_WORD);
            let inner = &rest[start + 2..end];
            let (charset, inner) = inner.split_once('?')?;
            let (encoding, inner) = inner.split_once('?')?;
            let (text, _) = inner.split_once("?=")?;
            let bytes = match encoding.to_ascii_lowercase().as_str() {
                "b" => base64(text),
                "q" => quoted_printable(text.replace('_', " ").as_bytes()),
                _ => return None,
            };
            let consumed = 2 + charset.len() + 1 + encoding.len() + 1 + text.len() + 2;
            Some((decode_charset(bytes, charset), consumed))
        })();
        let Some((word, consumed)) = decoded else {
            out.push_str(&rest[..start + 2]);
            rest = &rest[start + 2..];
            after_word = false;
            continue;
        };
        // RFC 2047 drops the whitespace between two encoded words.
        let gap = &rest[..start];
        if !(after_word && gap.trim().is_empty()) {
            out.push_str(gap);
        }
        out.push_str(&word);
        rest = &rest[start + consumed..];
        after_word = true;
    }
    out.push_str(rest);
    out
}

/// Line breaks and anything outside the alphabet are ignored.
fn base64(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    };
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for v in text.bytes().filter_map(value) {
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    out
}

/// `=E1` is a byte, `=` at a line's end a soft break.
fn quoted_printable(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if bytes.get(i + 1) == Some(&b'\n') {
                i += 2;
                continue;
            }
            if let Some(byte) = bytes
                .get(i + 1..i + 3)
                .and_then(|hex| std::str::from_utf8(hex).ok())
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multipart_reads_headers_and_plain_text() {
        let eml = "From: =?UTF-8?B?Sm/Do28=?= <joao@example.org>\r\n\
To: maria@example.org\r\n\
Subject: =?iso-8859-1?Q?Or=E7amento_da?=\r\n =?UTF-8?Q?_reforma?=\r\n\
Date: Tue, 6 Oct 2026 10:15:00 -0300\r\n\
Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
--b1\r\nContent-Type: multipart/alternative; boundary=b2\r\n\r\n\
--b2\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\n\
Segue o or=C3=A7amento, com valores =\r\natualizados.\r\n\
--b2\r\nContent-Type: text/html\r\n\r\n<p>Segue o <b>or&ccedil;amento</b></p>\r\n--b2--\r\n\
--b1\r\nContent-Type: application/pdf\r\nContent-Disposition: attachment; filename=a.pdf\r\n\
Content-Transfer-Encoding: base64\r\n\r\nJVBERi0=\r\n--b1--\r\n";
        let (text, subject) = mail_text(eml.as_bytes()).expect("text");
        assert_eq!(subject.as_deref(), Some("Orçamento da reforma"));
        assert!(
            text.starts_with("Subject: Orçamento da reforma\nFrom: João <joao@example.org>\n"),
            "{text}"
        );
        assert!(text.contains("Date: Tue, 6 Oct 2026 10:15:00 -0300"));
        assert!(
            text.contains("Segue o orçamento, com valores atualizados."),
            "{text}"
        );
        assert!(!text.contains("<p>") && !text.contains("JVBER"), "{text}");
    }

    #[test]
    fn encoded_bodies_and_charsets_decode() {
        let eml = "Subject: Aviso\nContent-Type: text/html; charset=utf-8\nContent-Transfer-Encoding: base64\n\nPHA+UmV1bmnDo288L3A+\n";
        let (text, _) = mail_text(eml.as_bytes()).expect("text");
        assert!(text.contains("Reunião"), "{text}");
        let latin = b"Subject: Ola\nContent-Type: text/plain; charset=ISO-8859-1\n\nRelat\xf3rio\n";
        assert!(mail_text(latin).expect("text").0.contains("Relatório"));
        let latin_9 = b"Content-Type: text/plain; charset=ISO-8859-15\n\n10 \xa4, c\xbdur\n";
        assert!(mail_text(latin_9).expect("text").0.contains("10 €, cœur"));
        // Most mail that says Latin-1 is Windows-1252, whose 0x9C is a letter.
        for charset in ["windows-1252", "iso-8859-1"] {
            let mut eml = format!("Content-Type: text/plain; charset={charset}\n\n").into_bytes();
            eml.extend_from_slice(b"Le chef-d'\x9cuvre\n");
            let (text, _) = mail_text(&eml).expect("text");
            assert!(text.contains("Le chef-d'œuvre"), "{charset}: {text}");
        }
        let polish = b"Content-Type: text/plain; charset=iso-8859-2\n\nStrona gb\xf3wna\n";
        assert!(!mail_text(polish).expect("text").0.contains('ó'));
    }

    /// RFC 2046, section 5.1: a part may have no headers, and is then plain text.
    #[test]
    fn headerless_part_keeps_first_paragraph() {
        let eml = "Content-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\n\r\nPrimeiro\r\n\r\nSegundo\r\n--b--\r\n";
        let (text, _) = mail_text(eml.as_bytes()).expect("text");
        assert_eq!(text.trim(), "Primeiro\n\nSegundo");
    }

    #[test]
    fn nested_parts_read_to_depth_limit() {
        let nested = |levels: usize| {
            let part = (0..levels).rev().fold("\nzebra\n".to_owned(), |inner, level| {
                format!(
                    "Content-Type: multipart/mixed; boundary=b{level}\n\n--b{level}\n{inner}--b{level}--\n"
                )
            });
            mail_text(part.as_bytes())
        };
        assert!(nested(MAX_DEPTH).expect("text").0.contains("zebra"));
        assert!(nested(MAX_DEPTH + 1).is_none_or(|(text, _)| !text.contains("zebra")));
    }

    #[test]
    fn overlong_encoded_word_stays_verbatim() {
        let word = format!("=?utf-8?q?{}?=", "a".repeat(MAX_ENCODED_WORD));
        assert_eq!(decode_words(&word), word);
        assert_eq!(decode_words("=?utf-8?q?Ol=C3=A1?="), "Olá");
    }
}
