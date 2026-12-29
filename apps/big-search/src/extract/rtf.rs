//! The text of an RTF document and the title its `{\info{\title …}}` declares. `\'e9`
//! is a byte of the document's code page, of which only Windows-1252 is read; `\u233` is
//! a Unicode character, followed by `\ucN` fallback characters to drop.
//!
//! Groups that are not text (fonts, styles, pictures, embedded objects, every `{\* …}`
//! destination) are skipped whole.
use super::decode::windows_1252;

const SKIPPED: &[&str] = &[
    "fonttbl",
    "colortbl",
    "stylesheet",
    "listtable",
    "listoverridetable",
    "rsidtbl",
    "pict",
    "object",
    "themedata",
    "colorschememapping",
    "datastore",
    "latentstyles",
    "xmlnstbl",
    "generator",
    "header",
    "footer",
    "headerl",
    "headerr",
    "footerl",
    "footerr",
    "fldinst",
    "filetbl",
    "revtbl",
    "author",
    "operator",
    "company",
    "subject",
    "keywords",
    "comment",
    "doccomm",
    "creatim",
    "revtim",
    "printim",
    "buptim",
];

/// Each level kept apart costs memory; deeper groups are read as part of their parent.
const MAX_GROUP_DEPTH: usize = 1024;

/// `fallback` is how many characters follow each `\u`.
#[derive(Clone, Copy)]
struct Group {
    skip: bool,
    title: bool,
    fallback: usize,
}

/// RTF's default is one fallback character after a `\u`.
const GROUP_START: Group = Group {
    skip: false,
    title: false,
    fallback: 1,
};

/// The document's text and declared title; `None` when the bytes are not RTF or hold no
/// text.
pub fn rtf_text(bytes: &[u8]) -> Option<(String, Option<String>)> {
    let bytes = bytes
        .trim_prefix(b"\xEF\xBB\xBF".as_slice())
        .trim_ascii_start();
    if !bytes.starts_with(b"{\\rtf") {
        return None;
    }
    let mut reader = RtfReader::default();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'{' => {
                if reader.stack.len() < MAX_GROUP_DEPTH {
                    reader.stack.push(reader.group);
                } else {
                    if reader.uncounted == 0 {
                        reader.past_cap = reader.group;
                    }
                    reader.uncounted += 1;
                }
                // `{\*\dest …}`: a destination a reader may ignore.
                if bytes[i + 1..].starts_with(b"\\*") {
                    reader.group.skip = true;
                }
                i += 1;
            }
            b'}' => {
                if reader.uncounted > 0 {
                    reader.uncounted -= 1;
                    if reader.uncounted == 0 {
                        reader.group = reader.past_cap;
                    }
                } else {
                    reader.group = reader.stack.pop().unwrap_or(reader.group);
                }
                i += 1;
            }
            b'\\' => i += 1 + reader.control(&bytes[i + 1..]),
            b'\r' | b'\n' => i += 1,
            _ => {
                let end = bytes[i..]
                    .iter()
                    .position(|b| matches!(b, b'{' | b'}' | b'\\' | b'\r' | b'\n'))
                    .map_or(bytes.len(), |n| i + n);
                for c in String::from_utf8_lossy(&bytes[i..end]).chars() {
                    reader.push_unless_fallback(c);
                }
                i = end;
            }
        }
    }
    let title = reader.title.trim().to_owned();
    let text = reader.text;
    (!text.trim().is_empty()).then(|| (text, (!title.is_empty()).then_some(title)))
}

struct RtfReader {
    text: String,
    title: String,
    stack: Vec<Group>,
    group: Group,
    /// Groups opened past [`MAX_GROUP_DEPTH`] and not closed yet.
    uncounted: usize,
    /// The group the first of them opened in, back when the last one closes.
    past_cap: Group,
    /// Fallback characters still to drop after a `\u`.
    pending_skip: usize,
    /// `\ansicpg` named a code page other than Windows-1252.
    unread_code_page: bool,
}

impl Default for RtfReader {
    fn default() -> Self {
        Self {
            text: String::new(),
            title: String::new(),
            stack: Vec::new(),
            group: GROUP_START,
            uncounted: 0,
            past_cap: GROUP_START,
            pending_skip: 0,
            unread_code_page: false,
        }
    }
}

impl RtfReader {
    fn push(&mut self, c: char) {
        if self.group.title {
            self.title.push(c);
        } else if !self.group.skip {
            self.text.push(c);
        }
    }

    /// `c` may be one of the fallbacks a `\u` asked to drop.
    fn push_unless_fallback(&mut self, c: char) {
        if self.pending_skip > 0 {
            self.pending_skip -= 1;
        } else {
            self.push(c);
        }
    }

    /// Reads what follows a backslash; returns how many bytes of `rest` it took.
    fn control(&mut self, rest: &[u8]) -> usize {
        match rest.first() {
            Some(b'\'') => {
                // `\'hh`: one byte in the document's code page.
                let byte = rest
                    .get(1..3)
                    .and_then(|hex| std::str::from_utf8(hex).ok())
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok());
                if let Some(byte) = byte {
                    self.push_unless_fallback(if self.unread_code_page && !byte.is_ascii() {
                        char::REPLACEMENT_CHARACTER
                    } else {
                        windows_1252(byte)
                    });
                }
                3
            }
            Some(c) if c.is_ascii_alphabetic() => self.control_word(rest),
            Some(&c) => {
                // A control symbol: `\{`, `\}` and `\\` are text, `\~` a space.
                match c {
                    b'{' | b'}' | b'\\' => self.push(char::from(c)),
                    b'~' => self.push(' '),
                    b'\n' | b'\r' => self.push('\n'),
                    _ => {}
                }
                1
            }
            None => 0,
        }
    }

    /// Reads a control word with its number and the space that ends it; returns how
    /// many bytes of `rest` it took.
    fn control_word(&mut self, rest: &[u8]) -> usize {
        let word_len = rest.iter().take_while(|c| c.is_ascii_alphabetic()).count();
        let word = std::str::from_utf8(&rest[..word_len]).unwrap_or("");
        let mut j = word_len;
        let sign = usize::from(rest.get(j) == Some(&b'-'));
        let digits = rest[j + sign..]
            .iter()
            .take_while(|c| c.is_ascii_digit())
            .count();
        let number = (digits > 0)
            .then(|| {
                std::str::from_utf8(&rest[j..j + sign + digits])
                    .ok()?
                    .parse::<i32>()
                    .ok()
            })
            .flatten();
        j += sign + digits;
        if rest.get(j) == Some(&b' ') {
            j += 1; // the space that ends a control word is not text
        }
        match word {
            // Raw bytes, usually a picture's, where a brace opens no group.
            "bin" => {
                let length = number.and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                j = j.saturating_add(length).min(rest.len());
            }
            "par" | "line" | "sect" | "page" | "row" => self.push('\n'),
            "tab" | "cell" => self.push('\t'),
            "endash" => self.push('–'),
            "emdash" => self.push('—'),
            "lquote" => self.push('‘'),
            "rquote" => self.push('’'),
            "ldblquote" => self.push('“'),
            "rdblquote" => self.push('”'),
            "bullet" => self.push('•'),
            "uc" => self.group.fallback = number.and_then(|n| usize::try_from(n).ok()).unwrap_or(1),
            "u" => {
                if let Some(n) = number {
                    // A negative value is a code above 0x7FFF written as a signed
                    // 16-bit number.
                    let code = if n < 0 { n + 65_536 } else { n };
                    if let Some(c) = u32::try_from(code).ok().and_then(char::from_u32) {
                        self.push(c);
                    }
                    self.pending_skip = self.group.fallback;
                }
            }
            "ansicpg" => self.unread_code_page = number.is_some_and(|page| page != 1252),
            "title" => self.group.title = true,
            "info" => self.group.skip = true,
            w if SKIPPED.contains(&w) => self.group.skip = true,
            _ => {}
        }
        j
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rtf_reads_text_and_title() {
        let rtf =
            br"{\rtf1\ansi\ansicpg1252\deff0{\fonttbl{\f0 Arial;}}{\colortbl;\red0\green0\blue0;}
{\info{\title Ata da reuni\'e3o}{\author Paulo}}{\*\generator Writer;}
\pard\f0\fs24 ATA DA REUNI\'C3O ORDIN\'C1RIA\par
Aos onze dias, \u8220?reuni\u227?o\u8221? \endash  pauta\tab item\par
{\pict\pngblip 89504e47}Fim\par}";
        let (text, title) = rtf_text(rtf).expect("text");
        assert_eq!(title.as_deref(), Some("Ata da reunião"));
        assert!(text.contains("ATA DA REUNIÃO ORDINÁRIA\n"), "{text:?}");
        assert!(
            text.contains("Aos onze dias, “reunião” – pauta"),
            "{text:?}"
        );
        assert!(text.contains("pauta\titem"), "{text:?}");
        assert!(
            !text.contains("Arial") && !text.contains("89504e47") && !text.contains("Paulo"),
            "{text:?}"
        );
        assert!(rtf_text(b"not rtf").is_none());
    }

    /// Bytes counted by `\bin` are not markup, and a count past the end takes the rest.
    #[test]
    fn rtf_binary_skipped() {
        for (rtf, text) in [
            (
                &br"{\rtf1 before{\pict\bin6 }}{{\\}after}"[..],
                "beforeafter",
            ),
            (br"{\rtf1 before\bin99999 {after}", "before"),
            (br"{\rtf1 before\bin-3 after}", "beforeafter"),
            (b"\xEF\xBB\xBF{\\rtf1 marked}", "marked"),
        ] {
            let (read, _) = rtf_text(rtf).unwrap();
            assert_eq!(read, text);
        }
    }

    #[test]
    fn rtf_deep_nesting_read() {
        let depth = MAX_GROUP_DEPTH * 4;
        let mut rtf = br"{\rtf1{\info{\title T}}{\fonttbl{\f0 Arial;}}".to_vec();
        rtf.extend(std::iter::repeat_n(b'{', depth));
        rtf.extend_from_slice(b"deep");
        rtf.extend(std::iter::repeat_n(b'}', depth));
        rtf.extend_from_slice(br"\par after}");
        let (text, title) = rtf_text(&rtf).expect("text");
        assert_eq!(title.as_deref(), Some("T"));
        assert_eq!(text, "deep\nafter");
    }

    /// A skipped destination past the cap hides the rest of its parent.
    #[test]
    fn rtf_nesting_is_capped() {
        const DEPTH: usize = 100_000;
        let mut rtf = br"{\rtf1 ".to_vec();
        rtf.extend(std::iter::repeat_n(b'{', DEPTH));
        rtf.extend_from_slice(br"{\*\ignored hidden}parent");
        rtf.extend(std::iter::repeat_n(b'}', DEPTH));
        rtf.extend_from_slice(br"after}");
        let (text, _) = rtf_text(&rtf).expect("text");
        assert_eq!(text, "after");
    }

    #[test]
    fn rtf_of_another_code_page() {
        let (text, _) = rtf_text(br"{\rtf1\ansi\ansicpg1251 \'cf\'f0 abc \u1055?}").expect("text");
        assert_eq!(text, "\u{fffd}\u{fffd} abc П");
    }

    #[test]
    fn rtf_skip_past_cap_ends() {
        let mut rtf = br"{\rtf1".to_vec();
        rtf.extend(std::iter::repeat_n(b'{', MAX_GROUP_DEPTH - 1));
        rtf.extend_from_slice(br"{\*\ignored hidden}visible");
        rtf.extend(std::iter::repeat_n(b'}', MAX_GROUP_DEPTH));
        let (text, _) = rtf_text(&rtf).expect("text");
        assert_eq!(text, "visible");
    }
}
