//! Changing the file: settings rewritten in place, folders added, removed or
//! changed by line, each edit checked against what TOML reads afterwards.

use std::io;
use std::path::{Path, PathBuf};

use crate::{
    Defaults, Preset, SourceEntry, apply_preset_in_memory, home_dir, parse, path, text_at,
};

/// Writes the values of one preset into `[defaults]`.
///
/// # Errors
///
/// When the file cannot be written.
pub fn apply_preset(preset: Preset) -> io::Result<()> {
    let values = preset_values(preset);
    let pairs: Vec<(&str, &str)> = values
        .iter()
        .map(|(key, literal)| (*key, literal.as_str()))
        .collect();
    set_defaults(&pairs)
}

/// The keys [`apply_preset_in_memory`] sets for `preset`, as the file writes them.
pub(crate) fn preset_values(preset: Preset) -> Vec<(&'static str, String)> {
    let mut defaults = Defaults::default();
    apply_preset_in_memory(&mut defaults, preset);
    let mode = string_literal(defaults.content_index_mode.as_str());
    let mut values = vec![
        ("names_only", defaults.names_only.to_string()),
        ("content", defaults.content.to_string()),
        ("metadata", defaults.metadata.to_string()),
        ("content_index_mode", mode),
        ("extract_max_mb", defaults.extract_max_mb.to_string()),
    ];
    if preset != Preset::NamesOnly {
        values.extend([
            ("text_max_mb", defaults.text_max_mb.to_string()),
            ("office_max_mb", defaults.office_max_mb.to_string()),
            ("pdf_max_mb", defaults.pdf_max_mb.to_string()),
            ("pdf_timeout_secs", defaults.pdf_timeout_secs.to_string()),
        ]);
    }
    values
}

/// Sets keys in `[defaults]`, leaving the rest of the file as it was. A value is
/// written as it stands, so a string has to arrive quoted, as [`string_literal`] writes
/// it.
///
/// # Errors
///
/// When the file cannot be written.
pub fn set_defaults(values: &[(&str, &str)]) -> io::Result<()> {
    edit(|lines| set_table_values(lines, "[defaults]", values))
}

/// Sets keys in `[origin]`, as [`set_defaults`] does.
///
/// # Errors
///
/// When the file cannot be written.
pub fn set_origin(values: &[(&str, &str)]) -> io::Result<()> {
    edit(|lines| set_table_values(lines, "[origin]", values))
}

/// Sets keys in `[history]`, as [`set_defaults`] does.
///
/// # Errors
///
/// When the file cannot be written.
pub fn set_history(values: &[(&str, &str)]) -> io::Result<()> {
    edit(|lines| set_table_values(lines, "[history]", values))
}

/// Adds a folder to index. One the file already lists is left as it is.
///
/// The first one added also writes the home folder: a file that lists none means home,
/// which would otherwise leave the search.
///
/// # Errors
///
/// When the file cannot be read or written.
pub fn add_source(source: &SourceEntry) -> io::Result<()> {
    let home = home_dir()?;
    edit(|lines| add_source_to(lines, source, &home))
}

/// Decided on the lines read under the write lock, so a folder another writer just
/// added is not added twice.
pub(crate) fn add_source_to(
    lines: &mut Vec<String>,
    source: &SourceEntry,
    home: &Path,
) -> io::Result<()> {
    let before = parsed(lines)?;
    let sources = source_entries(&before).to_vec();
    if sources.iter().any(|entry| is_folder(entry, &source.path)) {
        return Ok(());
    }
    // A file that lists no folder means home, which has to stay.
    let mut added = Vec::new();
    if sources.is_empty() && source.path != home {
        added.push(SourceEntry::new(home));
    }
    added.push(source.clone());
    // TOML strings are UTF-8: another name would be written as a different path.
    if let Some(entry) = added.iter().find(|entry| entry.path.to_str().is_none()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a UTF-8 path", entry.path.display()),
        ));
    }
    // Built from the entries, so a field that `append_source` leaves out is refused.
    let expected = with_sources(
        before,
        [sources, added.iter().map(source_value).collect()].concat(),
    );
    edit_lines_to(lines, &expected, |lines| {
        for entry in &added {
            append_source(lines, entry);
        }
    })
}

/// The file as TOML reads it, every key kept.
pub(crate) fn parsed(lines: &[String]) -> io::Result<toml::Table> {
    // Ended like the file, so a last line's `\r` is part of a line ending.
    format!("{}\n", lines.join("\n"))
        .parse::<toml::Table>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The `[[source]]` entries of a parsed file, in file order.
fn source_entries(table: &toml::Table) -> &[toml::Value] {
    table
        .get("source")
        .and_then(toml::Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn is_folder(entry: &toml::Value, path: &Path) -> bool {
    entry
        .get("path")
        .and_then(toml::Value::as_str)
        .is_some_and(|listed| Path::new(listed) == path)
}

/// `table` with these `[[source]]` entries; none leaves no `source` key.
fn with_sources(mut table: toml::Table, sources: Vec<toml::Value>) -> toml::Table {
    if sources.is_empty() {
        table.remove("source");
    } else {
        table.insert("source".to_owned(), toml::Value::Array(sources));
    }
    table
}

/// Keeps an edit by line only when the file then reads as `expected`, key for key: the
/// line editor sees headers, and TOML also sees strings and inline arrays.
fn edit_lines_to(
    lines: &mut Vec<String>,
    expected: &toml::Table,
    edit: impl FnOnce(&mut Vec<String>),
) -> io::Result<()> {
    let mut edited = lines.clone();
    edit(&mut edited);
    if !same_table(&parsed(&edited)?, expected) {
        return Err(unchanged_form());
    }
    *lines = edited;
    Ok(())
}

/// A NaN equals itself here, so a file holding one can be edited like any other.
fn same_table(left: &toml::Table, right: &toml::Table) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .all(|(key, value)| right.get(key).is_some_and(|other| same_value(value, other)))
}

fn same_value(left: &toml::Value, right: &toml::Value) -> bool {
    match (left, right) {
        (toml::Value::Float(left), toml::Value::Float(right)) => {
            left == right || (left.is_nan() && right.is_nan())
        }
        (toml::Value::Array(left), toml::Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_value(left, right))
        }
        (toml::Value::Table(left), toml::Value::Table(right)) => same_table(left, right),
        _ => left == right,
    }
}

/// Takes a folder out of the file. One it does not list is out already, and the file is
/// left as it was.
///
/// # Errors
///
/// [`io::ErrorKind::NotFound`] for the home folder of a file that lists no folder, and
/// [`io::ErrorKind::InvalidInput`] for the last folder listed, since a file that lists
/// none means home; otherwise when the file cannot be read or written.
pub fn remove_source(path: &Path) -> io::Result<()> {
    let home = home_dir()?;
    edit(|lines| remove_source_from(lines, path, &home))
}

pub(crate) fn remove_source_from(
    lines: &mut Vec<String>,
    path: &Path,
    home: &Path,
) -> io::Result<()> {
    let before = parsed(lines)?;
    let sources = source_entries(&before).to_vec();
    if !sources.iter().any(|entry| is_folder(entry, path)) {
        if path == home && sources.is_empty() {
            return Err(missing_source(path));
        }
        return Ok(());
    }
    let kept: Vec<toml::Value> = sources
        .into_iter()
        .filter(|entry| !is_folder(entry, path))
        .collect();
    if kept.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the last folder cannot be taken out: a file that lists none catalogues the home folder",
        ));
    }
    let blocks = source_blocks(lines)?;
    let expected = with_sources(before, kept);
    edit_lines_to(lines, &expected, |lines| {
        for block in blocks.iter().rev().filter(|block| block.is_folder(path)) {
            lines.drain(block.whole.clone());
        }
    })
}

/// Turns reading the text of a folder's files on or off. A file that lists no folder
/// means home: setting it for home writes that folder's block.
///
/// # Errors
///
/// [`io::ErrorKind::NotFound`] when the file has no `[[source]]` for `path`;
/// otherwise when the file cannot be read or written.
pub fn set_source_content(path: &Path, content: bool) -> io::Result<()> {
    let home = home_dir()?;
    edit(|lines| {
        if set_content_in(lines, path, &home, content)? {
            Ok(())
        } else {
            Err(missing_source(path))
        }
    })
}

/// Returns whether the file has a block for `path`. Decided on the lines read under the
/// write lock, like [`add_source`].
pub(crate) fn set_content_in(
    lines: &mut Vec<String>,
    path: &Path,
    home: &Path,
    content: bool,
) -> io::Result<bool> {
    let before = parsed(lines)?;
    let mut sources = source_entries(&before).to_vec();
    if sources.iter().any(|entry| is_folder(entry, path)) {
        for entry in sources.iter_mut().filter(|entry| is_folder(entry, path)) {
            if let Some(entry) = entry.as_table_mut() {
                entry.insert("content".to_owned(), toml::Value::Boolean(content));
            }
        }
        let blocks = source_blocks(lines)?;
        let literal = if content { "true" } else { "false" };
        let expected = with_sources(before, sources);
        edit_lines_to(lines, &expected, |lines| {
            for block in blocks.iter().rev().filter(|block| block.is_folder(path)) {
                upsert_line(lines, block.header + 1, block.whole.end, "content", literal);
            }
        })?;
        return Ok(true);
    }
    if path == home && sources.is_empty() {
        let entry = SourceEntry {
            content: Some(content),
            ..SourceEntry::new(home)
        };
        let mut appended = Vec::new();
        append_source(&mut appended, &entry);
        let expected = with_sources(before, source_entries(&parsed(&appended)?).to_vec());
        edit_lines_to(lines, &expected, |lines| append_source(lines, &entry))?;
        return Ok(true);
    }
    Ok(false)
}

fn unchanged_form() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the search settings file is written in a form this editor does not change",
    )
}

fn missing_source(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!(
            "no [[source]] for {} in the search settings file",
            path.display()
        ),
    )
}

/// A string as TOML writes it, on one line: control characters are escaped.
#[must_use]
pub fn string_literal(value: &str) -> String {
    let mut literal = String::with_capacity(value.len() + 2);
    literal.push('"');
    for character in value.chars() {
        match character {
            '"' => literal.push_str("\\\""),
            '\\' => literal.push_str("\\\\"),
            control if control.is_control() => {
                literal.push_str(&format!("\\u{:04X}", u32::from(control)));
            }
            other => literal.push(other),
        }
    }
    literal.push('"');
    literal
}

/// Reads the file, hands its lines to `change` and replaces it atomically, under a lock
/// beside it so that two writers at once keep both changes.
///
/// Only a missing file reads as empty. Any other read error, and a file that does not
/// parse, is returned before anything is written, or the person's file would be
/// replaced by one holding only the new setting.
pub(crate) fn edit(change: impl FnOnce(&mut Vec<String>) -> io::Result<()>) -> io::Result<()> {
    edit_file(&path()?, change)
}

pub(crate) fn edit_file(
    path: &Path,
    change: impl FnOnce(&mut Vec<String>) -> io::Result<()>,
) -> io::Result<()> {
    // A link (a dotfiles checkout, say) is edited where it points: the rename replaces
    // the target and the link stays.
    let path = match std::fs::canonicalize(path) {
        Ok(target) => target,
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => {
            path.to_path_buf()
        }
        Err(error) => return Err(error),
    };
    let _lock = lock_beside(&path)?;
    let (text, permissions) = match text_at(&path)? {
        Some(text) => (text, Some(std::fs::metadata(&path)?.permissions())),
        None => (String::new(), None),
    };
    if let Err(error) = parse(&text) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    // The rename would replace a file somebody made read-only, so its mode is checked
    // here.
    if permissions
        .as_ref()
        .is_some_and(std::fs::Permissions::readonly)
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the search settings file is read-only",
        ));
    }
    // A file with CRLF throughout is written back with CRLF; any other keeps
    // each line's own ending, the `\r` of a CRLF line staying in the line.
    let crlf = text.contains("\r\n") && !text.replace("\r\n", "").contains('\n');
    let (mut lines, ending): (Vec<String>, &str) = if crlf {
        (text.lines().map(String::from).collect(), "\r\n")
    } else if text.is_empty() {
        (Vec::new(), "\n")
    } else {
        let body = text.trim_suffix('\n');
        (body.split('\n').map(String::from).collect(), "\n")
    };
    let before = lines.clone();
    change(&mut lines)?;
    // Writing the same settings again would restart the service that watches the file,
    // or create a file that was not there.
    if lines == before {
        return Ok(());
    }
    let edited = format!("{}{ending}", lines.join(ending));
    // A table the line editor does not read (an inline one, say) could get a second
    // definition.
    if let Err(error) = parse(&edited) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, error));
    }
    write_atomically(&path, &edited, permissions)
}

/// Writes `text` as the file at `path` unless one is there. A link whose target is away
/// counts as a file.
///
/// # Errors
///
/// When the file cannot be looked for or written.
pub fn seed(path: &Path, text: &str) -> io::Result<()> {
    let taken = || Ok::<_, io::Error>(path.is_symlink() || path.try_exists()?);
    if taken()? {
        return Ok(());
    }
    let _lock = lock_beside(path)?;
    // Another writer may have created it while this one waited.
    if taken()? {
        return Ok(());
    }
    write_atomically(path, text, None)
}

/// The lock every writer of the file at `path` takes, held while the returned file is
/// open; it creates the folder. Taken beside the file a link points at, so two names
/// for one file share it.
fn lock_beside(path: &Path) -> io::Result<std::fs::File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path(path))?;
    lock.lock()?;
    Ok(lock)
}

/// Never removed: a writer waiting on a removed lock would hold a lock nobody
/// else sees.
fn lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.toml");
    path.with_file_name(format!(".{name}.lock"))
}

/// Writes beside the file and renames over it, with `permissions` when given: a reader
/// sees the old text or the new one.
///
/// Nothing is fsynced: a power cut may lose the last change, which costs repeating it.
///
/// # Errors
///
/// When the file beside it cannot be written or renamed; the file at `path` is
/// then as it was.
pub fn write_atomically(
    path: &Path,
    text: &str,
    permissions: Option<std::fs::Permissions>,
) -> io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static WRITES: AtomicU64 = AtomicU64::new(0);
    let parent = path.parent().unwrap_or(Path::new("."));
    let temporary = parent.join(format!(
        ".{}.{}.{}.new",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("config.toml"),
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())?;
            match permissions {
                Some(permissions) => file.set_permissions(permissions),
                None => Ok(()),
            }
        })
        .and_then(|()| std::fs::rename(&temporary, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// Sets `values` in `table`, kept only when the file then reads with exactly those
/// values there and nothing else changed. Values it already holds leave the file as it
/// was.
pub(crate) fn set_table_values(
    lines: &mut Vec<String>,
    table: &str,
    values: &[(&str, &str)],
) -> io::Result<()> {
    let before = parsed(lines)?;
    let mut expected = before.clone();
    let block = expected
        .entry(table.trim_matches(['[', ']']))
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let Some(block) = block.as_table_mut() else {
        return Err(unchanged_form());
    };
    for (key, literal) in values {
        block.insert((*key).to_owned(), literal_value(literal)?);
    }
    if same_table(&expected, &before) {
        return Ok(());
    }
    edit_lines_to(lines, &expected, |lines| set_in_table(lines, table, values))
}

/// The value a TOML literal stands for.
fn literal_value(literal: &str) -> io::Result<toml::Value> {
    format!("value = {literal}")
        .parse::<toml::Table>()
        .ok()
        .and_then(|mut table| table.remove("value"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{literal} is not a TOML value"),
            )
        })
}

/// Adds the table when the file has none.
pub(crate) fn set_in_table(lines: &mut Vec<String>, table: &str, values: &[(&str, &str)]) {
    let start = match lines
        .iter()
        .position(|line| header(line).as_deref() == Some(table))
    {
        Some(index) => index,
        None => {
            if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push(table.to_owned());
            lines.len() - 1
        }
    };
    let end = next_table(lines, start);
    for (key, literal) in values {
        upsert_line(lines, start + 1, end, key, literal);
    }
}

/// Where the table starting at `start` ends: the next header, or the end of the file.
pub(crate) fn next_table(lines: &[String], start: usize) -> usize {
    lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(index, line)| header(line).map(|_| index))
        .unwrap_or(lines.len())
}

/// The `[table]` or `[[array]]` header on this line, without its comment, the spaces
/// around the name or the quotes around it: `[[ source ]]` and `[["source"]]` read as
/// `[[source]]`. `None` when the line is no header.
pub(crate) fn header(line: &str) -> Option<String> {
    let code = without_comment(line).trim_start_matches('\u{feff}').trim();
    let (open, close) = if code.starts_with("[[") && code.ends_with("]]") {
        ("[[", "]]")
    } else if code.starts_with('[') && code.ends_with(']') && code.len() > 1 {
        ("[", "]")
    } else {
        return None;
    };
    let name = code[open.len()..code.len() - close.len()].trim();
    let name = ['"', '\'']
        .into_iter()
        .find_map(|quote| name.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(name);
    Some(format!("{open}{name}{close}"))
}

/// The line up to a `#` comment that is not inside a string.
pub(crate) fn without_comment(line: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, c) in line.char_indices() {
        match quote {
            // Only basic ("...") strings have escapes; literal ('...') ones
            // end at the next quote.
            Some('"') if escaped => escaped = false,
            Some('"') if c == '\\' => escaped = true,
            Some(open) if c == open => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '#' => return &line[..index],
            None => {}
        }
    }
    line
}

/// Rewrites `key` where it is, keeping its indentation and trailing comment, or appends
/// it after the last setting.
pub(crate) fn upsert_line(
    lines: &mut Vec<String>,
    start: usize,
    end: usize,
    key: &str,
    literal: &str,
) {
    let mut insert_at = end;
    for (index, line) in lines.iter_mut().enumerate().take(end).skip(start) {
        let trimmed = line.trim_start();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix(key)
            && rest.trim_start().starts_with('=')
        {
            *line = rewrite_assignment(line, key, literal);
            return;
        }
        insert_at = index + 1;
    }
    lines.insert(insert_at, format!("{key} = {literal}"));
}

fn rewrite_assignment(line: &str, key: &str, literal: &str) -> String {
    let indent: String = line.chars().take_while(|c| c.is_whitespace()).collect();
    // A line of a file that mixes endings keeps its own `\r`.
    let cr = if line.ends_with('\r') { "\r" } else { "" };
    match line.get(without_comment(line).len()..).map(str::trim_end) {
        Some(comment) if !comment.is_empty() => {
            format!("{indent}{key} = {literal}      {comment}{cr}")
        }
        _ => format!("{indent}{key} = {literal}{cr}"),
    }
}

/// One `[[source]]` block by line, paired with the folder TOML reads from the entry in
/// the same place. Where the lines and the parse disagree the pairing is wrong, and
/// [`edit_lines_to`] refuses the edit built on it.
pub(crate) struct SourceBlock {
    pub(crate) folder: Option<PathBuf>,
    pub(crate) header: usize,
    /// The block with its own comments above the header, up to what belongs to the next
    /// table.
    pub(crate) whole: std::ops::Range<usize>,
}

impl SourceBlock {
    pub(crate) fn is_folder(&self, path: &Path) -> bool {
        self.folder.as_deref() == Some(path)
    }
}

pub(crate) fn source_blocks(lines: &[String]) -> io::Result<Vec<SourceBlock>> {
    let folders = source_entries(&parsed(lines)?)
        .iter()
        .map(|entry| {
            entry
                .get("path")
                .and_then(toml::Value::as_str)
                .map(PathBuf::from)
        })
        .collect::<Vec<_>>();
    let mut blocks = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        if header(&lines[index]).as_deref() != Some("[[source]]") {
            index += 1;
            continue;
        }
        let next = next_table(lines, index);
        let end = if next < lines.len() {
            owned_comments_start(lines, next)
        } else {
            next
        };
        blocks.push((index, owned_comments_start(lines, index)..end));
        index = next;
    }
    Ok(folders
        .into_iter()
        .zip(blocks)
        .map(|(folder, (header, whole))| SourceBlock {
            folder,
            header,
            whole,
        })
        .collect())
}

/// Where the comments that belong to the table at `header` begin: the comment lines
/// right above it, when a blank line parts them from what comes before. Without one
/// they are the previous table's (a setting commented out), and those at the top of the
/// file are the file's.
fn owned_comments_start(lines: &[String], header: usize) -> usize {
    let mut start = header;
    while start > 0 && lines[start - 1].trim_start().starts_with('#') {
        start -= 1;
    }
    if start > 0 && start < header && lines[start - 1].trim().is_empty() {
        start
    } else {
        header
    }
}

pub(crate) fn append_source(lines: &mut Vec<String>, source: &SourceEntry) {
    if !lines.is_empty() && !lines.last().is_some_and(|line| line.trim().is_empty()) {
        lines.push(String::new());
    }
    lines.push("[[source]]".to_owned());
    lines.push(format!(
        "path = {}",
        string_literal(&source.path.to_string_lossy())
    ));
    if let Some(name) = &source.name {
        lines.push(format!("name = {}", string_literal(name)));
    }
    if let Some(content) = source.content {
        lines.push(format!("content = {content}"));
    }
    if let Some(metadata) = source.metadata {
        lines.push(format!("metadata = {metadata}"));
    }
    if let Some(follow) = source.follow_symlinks {
        lines.push(format!("follow_symlinks = {follow}"));
    }
    if let Some(policy) = source.symlink_policy {
        lines.push(format!(
            "symlink_policy = {}",
            string_literal(policy.as_str())
        ));
    }
    if source.removable {
        lines.push("removable = true".to_owned());
    }
    if source.network {
        lines.push("network = true".to_owned());
    }
}

/// `source` as TOML reads it from the file: the fields it sets, and none it leaves to
/// the defaults.
fn source_value(source: &SourceEntry) -> toml::Value {
    let mut entry = toml::Table::new();
    let path = source.path.to_string_lossy().into_owned();
    entry.insert("path".to_owned(), toml::Value::String(path));
    if let Some(name) = &source.name {
        entry.insert("name".to_owned(), toml::Value::String(name.clone()));
    }
    let flags = [
        ("content", source.content),
        ("metadata", source.metadata),
        ("follow_symlinks", source.follow_symlinks),
        ("removable", source.removable.then_some(true)),
        ("network", source.network.then_some(true)),
    ];
    for (key, value) in flags {
        if let Some(value) = value {
            entry.insert(key.to_owned(), toml::Value::Boolean(value));
        }
    }
    if let Some(policy) = source.symlink_policy {
        let policy = toml::Value::String(policy.as_str().to_owned());
        entry.insert("symlink_policy".to_owned(), policy);
    }
    toml::Value::Table(entry)
}
