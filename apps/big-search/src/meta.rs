//! What a file says about itself besides its text, indexed as words of its body: its
//! kind, the length and tags of audio and video, a picture's dimensions, and the
//! person's own tags. The text of a document without an extension is read from here
//! too, through [`crate::extract`].
//!
//! `symphonia`, `file-format` and `imagesize` are Rust without `unsafe`, so a crafted
//! media file cannot corrupt memory.
use crate::extract::ext_of;
use crate::regular_file;
use std::path::Path;

/// Largest file parsed for its kind, length or dimensions; a larger one keeps only its
/// tags.
const MAX_PARSED_BYTES: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Audio,
    Video,
    Image,
    Document,
    Archive,
    Other,
}

fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Audio => "audio",
        Kind::Video => "video",
        Kind::Image => "image",
        Kind::Document => "document",
        Kind::Archive => "archive",
        Kind::Other => "file",
    }
}

fn kind_from_ext(ext: &str) -> Option<Kind> {
    const VIDEO_EXTENSIONS: &[&str] = &[
        "3gp", "asf", "avi", "divx", "f4v", "flv", "m2ts", "m4v", "mkv", "mov", "mp4", "mpeg",
        "mpg", "mts", "ogv", "ts", "vob", "webm", "wmv",
    ];
    const AUDIO_EXTENSIONS: &[&str] = &[
        "aac", "ac3", "aif", "aiff", "ape", "dts", "flac", "m4a", "mka", "mp3", "oga", "ogg",
        "opus", "wav", "wma", "wv",
    ];
    const IMAGE_EXTENSIONS: &[&str] = &[
        "avif", "bmp", "dib", "exr", "gif", "heic", "heif", "ico", "jpe", "jpeg", "jpg", "pam",
        "pbm", "pgm", "png", "pnm", "ppm", "qoi", "svg", "tga", "tif", "tiff", "webp",
    ];
    Some(if AUDIO_EXTENSIONS.contains(&ext) {
        Kind::Audio
    } else if VIDEO_EXTENSIONS.contains(&ext) {
        Kind::Video
    } else if IMAGE_EXTENSIONS.contains(&ext) {
        Kind::Image
    } else {
        return None;
    })
}

fn kind_from_mime(mime: &str) -> Kind {
    let major = mime.split('/').next().unwrap_or("");
    match major {
        "audio" => Kind::Audio,
        "video" => Kind::Video,
        "image" => Kind::Image,
        _ if mime == "application/pdf" || mime.starts_with("text/") => Kind::Document,
        _ if mime.contains("zip") || mime.contains("tar") || mime.contains("compress") => {
            Kind::Archive
        }
        _ => Kind::Other,
    }
}

/// A tagged file, a media or image extension, or no extension: a PDF may be saved
/// without its `.pdf`.
pub(crate) fn is_meta_candidate(path: &Path) -> bool {
    if !read_tags(path).is_empty() {
        return true;
    }
    match ext_of(path).as_deref() {
        Some(ext) => matches!(
            kind_from_ext(ext),
            Some(Kind::Audio | Kind::Video | Kind::Image)
        ),
        None => true,
    }
}

/// The extended attribute desktops store user tags in.
const TAGS_XATTR: &str = "user.xdg.tags";
/// Longest attribute read, for a tag list or a source address; a longer one counts as
/// absent.
const MAX_XATTR_BYTES: usize = 4 * 1024;
/// Indexed before each tag, so a document about holidays does not match a search for
/// files tagged holidays.
pub(crate) const TAG_TOKEN_PREFIX: &str = "xdgtag";

#[must_use]
pub(crate) fn read_tags(path: &Path) -> Vec<String> {
    let Some(raw) = read_xattr(path, TAGS_XATTR) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(raw) else {
        return Vec::new();
    };
    text.split(',')
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `None` when the attribute is absent, empty or over [`MAX_XATTR_BYTES`].
pub(crate) fn read_xattr(path: &Path, name: &str) -> Option<Vec<u8>> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let name = std::ffi::CString::new(name).ok()?;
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
    if read <= 0 {
        return None;
    }
    buffer.truncate(usize::try_from(read).ok()?);
    Some(buffer)
}

/// The tags of `path` as the tokens the index stores.
#[must_use]
pub(crate) fn tag_text(path: &Path) -> Option<String> {
    let tags = read_tags(path);
    if tags.is_empty() {
        return None;
    }
    Some(
        tags.iter()
            .map(|tag| format!("{TAG_TOKEN_PREFIX}{}", normalize_tag(tag)))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// Lowercased and without the separators the tokenizer splits on, so "Imposto 2026" is
/// one token.
#[must_use]
pub(crate) fn normalize_tag(tag: &str) -> String {
    tag.to_lowercase()
        .chars()
        .filter(|character| character.is_alphanumeric())
        .collect()
}

/// The tags, kind and media facts of `path`, as words of its body. `with_text` adds the
/// text of a document typed by its bytes; one whose extension
/// [`crate::extract::content`] takes is read there.
pub(crate) fn metadata_text(path: &Path, with_text: bool) -> Option<String> {
    // Kept whatever the file turns out to be.
    let tags = tag_text(path);
    if std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) > MAX_PARSED_BYTES {
        return tags;
    }
    let ext = ext_of(path);
    let mut kind = ext.as_deref().and_then(kind_from_ext);
    let mut sniffed_mime: Option<String> = None;
    if kind.is_none()
        && let Some(file) = regular_file::open(path)
        && let Ok(fmt) = file_format::FileFormat::from_reader(file)
    {
        let mime = fmt.media_type();
        if mime != "application/octet-stream" {
            kind = Some(kind_from_mime(mime));
            sniffed_mime = Some(mime.to_string());
        }
    }
    let Some(kind) = kind else {
        return tags;
    };

    let mut parts: Vec<String> = tags.into_iter().collect();
    parts.push(kind_word(kind).to_string());
    match kind {
        Kind::Audio | Kind::Video => parts.extend(media_text(path)),
        Kind::Image => parts.extend(image_text(path)),
        Kind::Document if with_text && !crate::extract::is_content_path(path) => {
            if let Some(mime) = sniffed_mime.as_deref()
                && let Some(text) = crate::extract::content_for_mime(path, mime)
            {
                parts.push(text);
            }
        }
        _ => {}
    }
    if parts.len() == 1 && kind == Kind::Other {
        return None;
    }
    // A crafted comment tag can hold megabytes.
    let mut text = parts.join(" ");
    let cap = crate::extract::max_extract_bytes();
    if text.len() > cap {
        text.truncate(text.floor_char_boundary(cap));
    }
    Some(text)
}

/// The container's tag values and the duration in seconds; probing reads the header and
/// decodes nothing.
fn media_text(path: &Path) -> Vec<String> {
    use symphonia::core::formats::probe::Hint;
    use symphonia::core::formats::{FormatOptions, TrackType};
    use symphonia::core::io::MediaSourceStream;
    use symphonia::core::meta::MetadataOptions;
    use symphonia::core::units::{Duration, Timestamp};

    let mut out = Vec::new();
    let Some(file) = regular_file::open(path) else {
        return out;
    };
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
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
        return out;
    };

    let push_tags = |rev: &symphonia::core::meta::MetadataRevision, out: &mut Vec<String>| {
        for tag in &rev.media.tags {
            let value = tag.raw.value.to_string();
            if !value.is_empty() {
                out.push(value);
            }
        }
    };
    if let Some(rev) = format_reader.metadata().current() {
        push_tags(rev, &mut out);
    }
    let duration_track = format_reader
        .default_track(TrackType::Audio)
        .or_else(|| format_reader.default_track(TrackType::Video));
    if let Some(track) = duration_track
        && let Some(time_base) = track.time_base
    {
        let duration = track
            .duration
            .or_else(|| track.num_frames.map(Duration::new));
        if let Some(seconds) = duration
            .and_then(|duration| i64::try_from(duration.get()).ok())
            .and_then(|duration_ticks| time_base.calc_time(Timestamp::new(duration_ticks)))
            .map(|time| time.as_secs())
            && seconds > 0
        {
            out.push(seconds.to_string());
        }
    }
    out
}

/// The dimensions from the header alone.
fn image_text(path: &Path) -> Vec<String> {
    let Some(file) = regular_file::open(path) else {
        return Vec::new();
    };
    match imagesize::reader_size(std::io::BufReader::new(file)) {
        Ok(size) => vec![format!("{}x{}", size.width, size.height)],
        Err(_) => Vec::new(),
    }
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
    fn tags_are_indexed_as_reserved_tokens() {
        assert_eq!(normalize_tag("Imposto 2026"), "imposto2026");
        assert_eq!(normalize_tag("férias-verão"), "fériasverão");
        assert_eq!(normalize_tag("  "), "");
    }

    #[test]
    fn desktop_tag_list_is_read() {
        let dir = crate::test_env::scratch_dir("big-search-tags");
        let file = dir.join("tagged.bin");
        std::fs::write(&file, b"contents").expect("write");
        assert!(read_tags(&file).is_empty(), "no attribute, no tags");
        assert_eq!(tag_text(&file), None);

        // As the desktop writes it: comma-separated, with spaces.
        if write_xattr(&file, TAGS_XATTR, "Férias, Imposto 2026,, ".as_bytes()) {
            assert_eq!(read_tags(&file), ["Férias", "Imposto 2026"]);
            assert_eq!(
                tag_text(&file).as_deref(),
                Some("xdgtagférias xdgtagimposto2026")
            );
            assert!(
                is_meta_candidate(&file),
                "a tagged file must be indexed whatever its type"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_from_ext_maps_media() {
        assert_eq!(kind_from_ext("mp3"), Some(Kind::Audio));
        assert_eq!(kind_from_ext("mkv"), Some(Kind::Video));
        assert_eq!(kind_from_ext("mp4"), Some(Kind::Video));
        assert_eq!(kind_from_ext("png"), Some(Kind::Image));
        assert_eq!(kind_from_ext("jpeg"), Some(Kind::Image));
        assert_eq!(kind_from_ext("txt"), None);
        assert_eq!(kind_from_ext("pdf"), None);
    }

    #[test]
    fn kind_from_mime_maps_major_type() {
        assert_eq!(kind_from_mime("audio/mpeg"), Kind::Audio);
        assert_eq!(kind_from_mime("video/x-matroska"), Kind::Video);
        assert_eq!(kind_from_mime("image/png"), Kind::Image);
        assert_eq!(kind_from_mime("application/pdf"), Kind::Document);
        assert_eq!(kind_from_mime("text/plain"), Kind::Document);
        assert_eq!(kind_from_mime("application/zip"), Kind::Archive);
        assert_eq!(kind_from_mime("application/x-spurious"), Kind::Other);
    }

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

    #[test]
    fn image_text_reads_png_dimensions() {
        let dir = crate::test_env::scratch_dir("bsmeta");
        let path = dir.join("pic.png");
        std::fs::write(&path, minimal_png(320, 240)).unwrap();
        assert_eq!(image_text(&path), vec!["320x240".to_string()]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn metadata_text_within_cap() {
        use crate::test_env::{EnvVarGuard, env_lock};
        let _lock = env_lock();
        let _cap = EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", "1");
        let dir = crate::test_env::scratch_dir("bsmeta-cap");
        let path = dir.join("script");
        let mut script = b"#!/bin/sh\n".to_vec();
        script.extend(b"echo x\n".repeat(300_000));
        std::fs::write(&path, script).unwrap();
        let text = metadata_text(&path, true).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(text.starts_with("document #!/bin/sh"), "{}", &text[..40]);
        assert_eq!(text.len(), 1 << 20);
    }

    #[test]
    fn tag_kept_past_size_cap() {
        let dir = crate::test_env::scratch_dir("bsmeta-large-tagged");
        let path = dir.join("viagem.mp4");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_PARSED_BYTES + 1).unwrap();
        if !tag_tests::write_xattr(&path, TAGS_XATTR, b"ferias") {
            eprintln!("skipped: no user attributes on this filesystem");
            return;
        }
        assert_eq!(metadata_text(&path, true).as_deref(), Some("xdgtagferias"));
    }

    #[test]
    fn sniffed_document_text_follows_content_policy() {
        let dir = crate::test_env::scratch_dir("bsmeta-policy");
        let path = dir.join("notes");
        std::fs::write(&path, "#!/bin/sh\necho segredo\n").unwrap();
        let with = metadata_text(&path, true).unwrap_or_default();
        let without = metadata_text(&path, false).unwrap_or_default();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(with.contains("segredo"), "{with:?}");
        assert_eq!(without, "document");
    }
}
