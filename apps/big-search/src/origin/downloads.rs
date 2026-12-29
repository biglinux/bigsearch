//! Where a finished download lands, and the site it came from.
//!
//! A browser that follows the freedesktop convention leaves the source address in
//! the `user.xdg.origin.url` attribute, read here for a regular file directly in
//! the downloads folder. Only the host of an address is kept, from
//! `browser_downloads` too, which goes through [`domain_from_url`].
use std::path::{Path, PathBuf};

pub(super) fn should_probe_xdg_origin(path: &Path) -> bool {
    should_probe_xdg_origin_in_downloads(path, &downloads_dir())
}

fn should_probe_xdg_origin_in_downloads(path: &Path, downloads: &Path) -> bool {
    if !is_regular_file(path) {
        return false;
    }
    looks_like_completed_download(path, downloads)
}

fn looks_like_completed_download(path: &Path, downloads: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            !name.ends_with(".crdownload")
                && !name.ends_with(".part")
                && !name.ends_with(".download")
                && path.parent().is_some_and(|parent| parent == downloads)
        })
}

fn is_regular_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|metadata| metadata.file_type().is_file())
        .unwrap_or(false)
}

fn downloads_dir() -> PathBuf {
    downloads_dir_from(
        std::env::var_os("XDG_DOWNLOAD_DIR").map(PathBuf::from),
        &crate::paths::config_home(),
        &crate::paths::home_dir(),
    )
}

/// The session's download folder, else the one in `user-dirs.dirs`, else
/// `Downloads` in `home`.
fn downloads_dir_from(session: Option<PathBuf>, config_home: &Path, home: &Path) -> PathBuf {
    if let Some(path) = session {
        return expand_home(path, home);
    }
    if let Some(path) = parse_user_download_dir(&config_home.join("user-dirs.dirs"), home) {
        return path;
    }
    home.join("Downloads")
}

fn parse_user_download_dir(path: &Path, home: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(path).ok()?;
    for line in text.lines() {
        let line = line.trim();
        let Some(value) = line.strip_prefix("XDG_DOWNLOAD_DIR=") else {
            continue;
        };
        let value = value.trim_matches('"');
        return Some(expand_user_dir_value(value, home));
    }
    None
}

fn expand_user_dir_value(value: &str, home: &Path) -> PathBuf {
    if let Some(rest) = value.strip_prefix("$HOME/") {
        return home.join(rest);
    }
    expand_home(PathBuf::from(value), home)
}

fn expand_home(path: PathBuf, home: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(rest) = text.strip_prefix("~/") {
        return home.join(rest);
    }
    path
}

pub(super) fn read_xdg_origin_domain(path: &Path) -> Option<String> {
    let url = crate::meta::read_xattr(path, "user.xdg.origin.url")?;
    domain_from_url(std::str::from_utf8(&url).ok()?.trim())
}

/// The host an address names, and nothing else from it: the path or query may
/// carry a signed token.
///
/// The address comes from a browser's list or a file's attribute, so anything but
/// a plain host name or an IP literal is refused before it is stored and printed.
pub(crate) fn domain_from_url(url: &str) -> Option<String> {
    let url = url.trim_prefix("blob:");
    let after_scheme = url.split_once("://")?.1;
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let authority = authority.rsplit('@').next()?;
    let host = if let Some(rest) = authority.strip_prefix('[') {
        let literal = rest.split(']').next()?;
        let valid = literal.len() <= 45
            && literal
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b':' || byte == b'.');
        valid.then_some(literal)?
    } else {
        let name = authority.split(':').next()?;
        let name = name.trim_prefix("www.");
        let valid = name.len() <= 253
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._".contains(&byte));
        valid.then_some(name)?
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_attribute_read_as_site() {
        let dir = crate::test_env::scratch_dir("big-search-origin-xattr");
        let file = dir.join("a.pdf");
        std::fs::write(&file, b"pdf").expect("write");
        assert_eq!(read_xdg_origin_domain(&file), None);
        let url = b" https://user@Files.Example.org/a.pdf?sig=1\n";
        if crate::meta::tag_tests::write_xattr(&file, "user.xdg.origin.url", url) {
            assert_eq!(
                read_xdg_origin_domain(&file).as_deref(),
                Some("files.example.org")
            );
        }
    }

    #[test]
    fn address_keeps_only_the_site() {
        let cases = [
            ("https://Example.com/files/a.pdf", Some("example.com")),
            ("https://user@[2001:db8::1]/a", Some("2001:db8::1")),
            (
                "https://chatgpt.com/backend-api/estuary/content?id=file_00&sig=4c69600f",
                Some("chatgpt.com"),
            ),
            (
                "blob:https://web.whatsapp.com/a9c27299",
                Some("web.whatsapp.com"),
            ),
            (
                "https://user:secret@www.example.org:8443/x.zip",
                Some("example.org"),
            ),
            ("https://\x1b]0;evil\x07/", None),
            ("https://a b.example/", None),
            ("https://[::1\x1b]/", None),
            ("about:blank", None),
            ("not a url", None),
        ];
        for (url, host) in cases {
            assert_eq!(domain_from_url(url).as_deref(), host, "{url:?}");
        }
        let long = format!("https://{}.example/", "a".repeat(250));
        assert_eq!(domain_from_url(&long), None);
    }

    #[test]
    fn downloads_folder_by_precedence() {
        let config = crate::test_env::scratch_dir("bs-origin-user-dirs");
        let home = Path::new("/home/p");
        assert_eq!(
            downloads_dir_from(None, &config, home),
            Path::new("/home/p/Downloads")
        );
        std::fs::write(
            config.join("user-dirs.dirs"),
            "XDG_DOWNLOAD_DIR=\"$HOME/Baixados\"\n",
        )
        .unwrap();
        assert_eq!(
            downloads_dir_from(None, &config, home),
            Path::new("/home/p/Baixados")
        );
        assert_eq!(
            downloads_dir_from(Some(PathBuf::from("~/Dl")), &config, home),
            Path::new("/home/p/Dl")
        );
    }

    #[test]
    fn probe_accepts_completed_direct_downloads() {
        let base = crate::test_env::scratch_dir("bs-origin-download-probe");
        let downloads = base.join("Downloads");
        let nested = downloads.join("project");
        std::fs::create_dir_all(&nested).unwrap();
        let direct = downloads.join("recipe.pdf");
        let partial = downloads.join("recipe.pdf.crdownload");
        let nested_file = nested.join("package.json");
        std::fs::write(&direct, b"download").unwrap();
        std::fs::write(&partial, b"partial").unwrap();
        std::fs::write(&nested_file, b"nested").unwrap();

        assert!(should_probe_xdg_origin_in_downloads(&direct, &downloads));
        assert!(!should_probe_xdg_origin_in_downloads(&partial, &downloads));
        assert!(!should_probe_xdg_origin_in_downloads(
            &nested_file,
            &downloads
        ));
        assert!(!should_probe_xdg_origin_in_downloads(&nested, &downloads));
    }
}
