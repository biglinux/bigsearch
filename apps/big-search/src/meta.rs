//! What a file says about itself besides its text, indexed as words of its body: the
//! tags of audio and video, a picture's dimensions and the person's own tags.
//!
//! `symphonia` and `imagesize` are Rust without `unsafe`, so a crafted media file cannot
//! corrupt memory.
use crate::extract::ext_of;
use crate::regular_file::{self, OpenedFile};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Most bytes read of one media file, whatever its size: `symphonia` holds a tag or an
/// index whole in memory, and `imagesize` looks for the size until the file ends. An
/// hour of sound has under 1 MiB of them.
const MAX_HEADER_BYTES: usize = 32 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Media {
    /// Audio or video.
    Stream,
    Picture,
}

/// The formats `symphonia` and `imagesize` read. Another one would be read in search of
/// a header neither knows.
fn media_from_ext(ext: &str) -> Option<Media> {
    Some(match ext {
        "flac" | "m4a" | "m4b" | "m4v" | "mka" | "mkv" | "mov" | "mp3" | "mp4" | "oga" | "ogg"
        | "ogv" | "opus" | "spx" | "webm" => Media::Stream,
        "avif" | "bmp" | "dib" | "exr" | "gif" | "heic" | "heif" | "ico" | "jpe" | "jpeg"
        | "jpg" | "jxl" | "pam" | "pbm" | "pgm" | "png" | "pnm" | "ppm" | "psd" | "qoi" | "tga"
        | "tif" | "tiff" | "webp" => Media::Picture,
        _ => return None,
    })
}

/// Audio, video and pictures, of which only the header is read.
pub(crate) fn is_media_path(path: &Path) -> bool {
    ext_of(path).as_deref().and_then(media_from_ext).is_some()
}

/// Whether the person gave `path` a tag. An error when its attributes cannot be read.
pub(crate) fn is_tagged(path: &Path) -> io::Result<bool> {
    Ok(tag_text(path)?.is_some())
}

/// The extended attribute desktops store user tags in.
const TAGS_XATTR: &str = "user.xdg.tags";
/// Longest attribute read, for a tag list or a source address; a longer one counts as
/// absent.
const MAX_XATTR_BYTES: usize = 4 * 1024;

/// `None` when the attribute is absent, empty or over [`MAX_XATTR_BYTES`], or when the
/// filesystem has none.
pub(crate) fn read_xattr(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let name = std::ffi::CString::new(name)?;
    let mut buffer = vec![0_u8; MAX_XATTR_BYTES];
    // SAFETY: both strings are NUL-terminated and the buffer is `len` bytes.
    let read = unsafe {
        libc::getxattr(
            path.as_ptr(),
            name.as_ptr(),
            buffer.as_mut_ptr().cast(),
            buffer.len(),
        )
    };
    if let Ok(read) = usize::try_from(read) {
        buffer.truncate(read);
        return Ok((read > 0).then_some(buffer));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA | libc::ERANGE | libc::ENOTSUP) => Ok(None),
        _ => Err(error),
    }
}

/// The person's tags on `path`, which the attribute separates with commas.
fn tag_text(path: &Path) -> io::Result<Option<String>> {
    let Some(list) = read_xattr(path, TAGS_XATTR)?.and_then(|list| String::from_utf8(list).ok())
    else {
        return Ok(None);
    };
    let tags: Vec<&str> = list
        .split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .collect();
    Ok((!tags.is_empty()).then(|| tags.join(" ")))
}

/// The person's tags and the media facts of `path`, as words of its body.
pub(crate) fn metadata_text(path: &Path) -> Option<String> {
    let mut parts: Vec<String> = tag_text(path).ok().flatten().into_iter().collect();
    match ext_of(path).as_deref().and_then(media_from_ext) {
        Some(Media::Stream) => parts.extend(stream_tags(path)),
        Some(Media::Picture) => parts.extend(picture_size(path)),
        None => {}
    }
    // A crafted comment tag can hold megabytes.
    let mut text = parts.join(" ");
    text.truncate(text.floor_char_boundary(crate::extract::max_extract_bytes()));
    (!text.is_empty()).then_some(text)
}

/// Reads until [`MAX_HEADER_BYTES`] are spent, then fails.
struct Header {
    file: OpenedFile,
    left: usize,
}

impl Header {
    fn open(path: &Path) -> Option<Self> {
        Some(Self {
            file: regular_file::open(path)?,
            left: MAX_HEADER_BYTES,
        })
    }
}

impl Read for Header {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let wanted = buf.len().min(self.left);
        let read = self.file.read(&mut buf[..wanted])?;
        self.left -= read;
        Ok(read)
    }
}

impl Seek for Header {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.file.seek(to)
    }
}

impl symphonia::core::io::MediaSource for Header {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.file.size().ok()
    }
}

/// The values of the container's text tags; probing reads the header and decodes nothing.
fn stream_tags(path: &Path) -> Vec<String> {
    use symphonia::core::formats::FormatOptions;
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::{MetadataOptions, RawValue};

    let mut values = Vec::new();
    let Some(header) = Header::open(path) else {
        return values;
    };
    let mss = MediaSourceStream::new(Box::new(header), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = ext_of(path) {
        hint.with_extension(&ext);
    }
    let Ok(mut format_reader) = symphonia::default::get_probe().probe(
        &hint,
        mss,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) else {
        return values;
    };
    let mut metadata = format_reader.metadata();
    // A file may carry several sets of tags, each a revision.
    while let Some(revision) = metadata.current() {
        let tracks = revision.per_track.iter().map(|track| &track.metadata);
        for tag in std::iter::once(&revision.media)
            .chain(tracks)
            .flat_map(|container| &container.tags)
        {
            match &tag.raw.value {
                RawValue::String(value) => values.push(value.to_string()),
                RawValue::StringList(list) => values.extend(list.iter().cloned()),
                // A year or a track number.
                RawValue::SignedInt(_) | RawValue::UnsignedInt(_) => {
                    values.push(tag.raw.value.to_string());
                }
                // A program's private data, or a flag.
                _ => {}
            }
        }
        if metadata.pop().is_none() {
            break;
        }
    }
    values
}

/// The dimensions from the header alone.
fn picture_size(path: &Path) -> Option<String> {
    let header = io::BufReader::new(Header::open(path)?);
    let size = imagesize::reader_size(header).ok()?;
    Some(format!("{}x{}", size.width, size.height))
}

#[cfg(test)]
pub(crate) mod tag_tests {
    use super::*;

    /// Whether the filesystem accepted the attribute.
    pub(crate) fn write_xattr(path: &Path, name: &str, value: &[u8]) -> bool {
        use std::os::unix::ffi::OsStrExt as _;
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        let Ok(name) = std::ffi::CString::new(name) else {
            return false;
        };
        // SAFETY: both strings are NUL-terminated and the value slice is `len`.
        let written = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
            )
        };
        written == 0
    }

    #[test]
    fn desktop_tag_list_is_read() {
        let dir = crate::test_env::scratch_dir("big-search-tags");
        let file = dir.join("tagged.bin");
        std::fs::write(&file, b"contents").expect("write");
        assert_eq!(tag_text(&file).unwrap(), None);

        // As the desktop writes it: comma-separated, with spaces.
        if write_xattr(&file, TAGS_XATTR, "Férias, Imposto 2026,, ".as_bytes()) {
            assert_eq!(
                tag_text(&file).unwrap().as_deref(),
                Some("Férias Imposto 2026")
            );
            assert_eq!(metadata_text(&file), tag_text(&file).unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The signature and an IHDR, all `imagesize` reads.
    fn minimal_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend_from_slice(&[0, 0, 0, 13]); // IHDR length
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&width.to_be_bytes());
        png.extend_from_slice(&height.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]); // bit depth, color type, etc.
        png.extend_from_slice(&[0, 0, 0, 0]); // CRC, which imagesize ignores
        png
    }

    /// An ID3v2.4 tag with `frames`, then silence in 128 kbit/s MPEG-1 Layer III.
    fn minimal_mp3(frames: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        // Seven bits a byte, so no size looks like the start of audio.
        let size = |bytes: usize| [21, 14, 7, 0].map(|shift| (bytes >> shift) as u8 & 0x7F);
        let mut tag = Vec::new();
        for (name, body) in frames {
            tag.extend_from_slice(*name);
            tag.extend_from_slice(&size(body.len()));
            tag.extend_from_slice(&[0, 0]);
            tag.extend_from_slice(body);
        }
        let mut mp3 = b"ID3\x04\x00\x00".to_vec();
        mp3.extend_from_slice(&size(tag.len()));
        mp3.append(&mut tag);
        for _ in 0..8 {
            let mut frame = [0_u8; 417];
            frame[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x00]);
            mp3.extend_from_slice(&frame);
        }
        mp3
    }

    #[test]
    fn media_facts_are_read() {
        let dir = crate::test_env::scratch_dir("bsmeta");
        let song = minimal_mp3(&[
            (b"TPE1", b"\x03Elis Regina"),
            (b"PRIV", b"player\0\xDE\xAD\xBE\xEF"),
            (b"TDRC", b"\x031974"),
        ]);
        for (name, bytes, facts) in [
            ("pic.png", minimal_png(320, 240), Some("320x240")),
            ("song.mp3", song, Some("Elis Regina 1974")),
            ("notes.txt", b"Elis Regina".to_vec(), None),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(metadata_text(&path).as_deref(), facts, "{name}");
        }
    }

    #[test]
    fn crafted_tag_is_cut() {
        use crate::test_env::{EnvVarGuard, env_lock};
        let _lock = env_lock();
        let _cap = EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");
        let dir = crate::test_env::scratch_dir("bsmeta-cap");
        let path = dir.join("song.mp3");
        let title = [b"\x03".as_slice(), &b"x".repeat(3 << 19)].concat();
        std::fs::write(&path, minimal_mp3(&[(b"TIT2", &title)])).unwrap();
        assert_eq!(metadata_text(&path).map(|text| text.len()), Some(1 << 20));
    }

    /// The size of the file does not count, only what is read of it.
    #[test]
    fn header_over_limit_unread() {
        use std::os::unix::fs::FileExt as _;
        let dir = crate::test_env::scratch_dir("bsmeta-limit");
        let path = dir.join("pic.jpg");
        let picture = std::fs::File::create(&path).unwrap();
        // Each skipped segment costs the reader one buffer, 8 KiB.
        for (segments, facts) in [(1, Some("320x240")), (MAX_HEADER_BYTES as u64 >> 13, None)] {
            picture.write_all_at(b"\xFF\xD8", 0).unwrap();
            for segment in 0..segments {
                picture
                    .write_all_at(b"\xFF\xE1\xFF\xFF", 2 + segment * 0x1_0001)
                    .unwrap();
            }
            picture
                .write_all_at(
                    b"\xFF\xC0\x00\x11\x08\x00\xF0\x01\x40",
                    2 + segments * 0x1_0001,
                )
                .unwrap();
            assert_eq!(metadata_text(&path).as_deref(), facts, "{segments}");
        }

        let path = dir.join("song.mp3");
        let artist = (b"TPE1", b"\x03Elis Regina".as_slice());
        let padding = vec![0; MAX_HEADER_BYTES];
        for (frames, facts) in [
            (vec![artist], Some("Elis Regina")),
            (vec![artist, (b"PRIV", &padding)], None),
        ] {
            std::fs::write(&path, minimal_mp3(&frames)).unwrap();
            let file = std::fs::File::options().append(true).open(&path).unwrap();
            file.set_len(4 * MAX_HEADER_BYTES as u64).unwrap();
            assert_eq!(metadata_text(&path).as_deref(), facts);
        }
    }
}
