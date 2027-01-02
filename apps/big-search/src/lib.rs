//! The library behind the `big-search` binary, its integration tests and the fuzz
//! targets.
//!
//! - `analysis`: the terms names and text are cut into.
//! - `browser_downloads`: the download histories of the browsers.
//! - `catalogue`: the paths found in the sources, with their times and sizes.
//! - `cjk_tokenizer`: words, and bigrams for scripts written without spaces.
//! - `content`: the background pass that reads documents into the content index.
//! - `daemon_status`: what the running service says it is doing.
//! - `epoch`: the times the stores keep.
//! - `extract`: the text of a document, whatever its format.
//! - `fold`: the one form names, pages and content words are compared in.
//! - `history`: earlier versions of documents.
//! - `index`: the two tantivy indexes, their schemas and their merges.
//! - `ipc`: the socket server.
//! - `meta`: a file's kind, duration, dimensions and tags, as words of its body.
//! - `mime`: the media type of a file.
//! - `mounts`: which mount holds a path.
//! - `nosync_dir`: the index directory, written without `fsync`.
//! - `origin`: where a file came from.
//! - `paths`: where the indexes, the catalogue and the socket live.
//! - `query`: name, content and combined search.
//! - `recovery`: bringing the indexes and the catalogue back in line after a crash.
//! - `regular_file`: opening an untrusted path that must be a regular file.
//! - `scan`, `scan_roots`: the walk of visible files; the folders it starts from.
//! - `settings`: the settings in force.
//! - `simplified_chinese`: Traditional to Simplified Chinese characters.
//! - `sources`: the folders to index.
//! - `sqlite`: how the stores are opened.
//! - `throttle`: background priority and the pacing of the content pass.
//! - `watch`: following changes with inotify.
#![expect(
    clippy::missing_errors_doc,
    reason = "the binary's own library: a section names only an error its caller tells apart"
)]
mod analysis;
pub mod browser_downloads;
pub mod catalogue;
pub mod cjk_tokenizer;
pub mod content;
pub mod daemon_status;
pub mod epoch;
pub mod extract;
pub mod fold;
pub mod history;
pub mod index;
pub mod ipc;
pub mod meta;
pub mod mime;
pub mod mounts;
mod nosync_dir;
pub mod origin;
pub mod paths;
pub mod query;
pub mod recovery;
mod regular_file;
pub mod scan;
pub mod scan_roots;
pub mod settings;
mod simplified_chinese;
pub mod sources;
mod sqlite;
#[cfg(test)]
mod test_env;
pub mod throttle;
pub mod watch;

/// The package's version where the recipe gives it, else the version of `Cargo.toml`.
pub const VERSION: &str = match option_env!("BIG_SEARCH_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// `text` with its control and bidirectional characters written as escapes (`\u{1b}`):
/// a file name can hold a sequence that sets the clipboard, or an override that shows
/// `exe.txt` for `txt.exe`.
#[must_use]
pub fn terminal_text(text: &str) -> std::borrow::Cow<'_, str> {
    let hidden = |c: char| {
        c.is_control()
            || matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    if !text.contains(hidden) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut shown = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if hidden(c) {
            shown.extend(c.escape_default());
        } else {
            shown.push(c);
        }
    }
    std::borrow::Cow::Owned(shown)
}
