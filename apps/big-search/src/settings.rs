//! The settings in force: the person's `config.toml`, whose shape
//! `big-search-config` owns, the `BIG_SEARCH_*` variables over it, and limits
//! that follow the machine's memory. The folders it lists are in `sources`.
use std::path::Path;
use std::sync::OnceLock;

pub use big_search_config::{ContentIndexMode, SymlinkPolicy};
use big_search_config::{Defaults, SearchConfig as ConfigFile};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedContentIndexMode {
    Basic,
    Freqs,
}

impl ResolvedContentIndexMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Basic => "basic",
            Self::Freqs => "freqs",
        }
    }
}

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
pub(crate) const LOW_MEMORY_THRESHOLD_BYTES: u64 = 6 * GIB;

pub(crate) fn content_or(configured: bool) -> bool {
    env_bool("BIG_SEARCH_CONTENT").unwrap_or(configured)
}

pub(crate) fn metadata_or(configured: bool) -> bool {
    env_bool("BIG_SEARCH_META").unwrap_or(configured)
}

/// The configuration this process applies: the file with the `BIG_SEARCH_*` variables
/// over it.
pub fn in_force() -> ConfigFile {
    let mut config = read_config().clone();
    let defaults = &mut config.defaults;
    defaults.names_only = names_only();
    defaults.content = content_or(defaults.content);
    defaults.metadata = metadata_or(defaults.metadata);
    defaults.content_index_mode = content_index_mode();
    defaults.extract_max_mb = configured_extract_max_mb();
    defaults.text_max_mb = text_max_input_bytes() / MIB;
    defaults.office_max_mb = configured_office_max_mb();
    defaults.pdf_max_mb = pdf_max_input_bytes() / MIB;
    defaults.pdf_timeout_secs = pdf_timeout_secs();
    defaults.content_cooldown_secs = content_cooldown().as_secs();
    defaults.follow_symlinks = follow_symlinks(defaults);
    let origin = crate::origin::settings();
    config.origin.enabled = origin.enabled;
    config.origin.browser_history = origin.browser_history;
    config
}

/// Whether only names are indexed, whatever each source asks for.
pub fn names_only() -> bool {
    env_bool("BIG_SEARCH_NAMES_ONLY").unwrap_or_else(|| read_config().defaults.names_only)
}

pub fn content_index_enabled() -> bool {
    !names_only()
}

/// The detail asked for in the postings of the content index, before
/// [`resolved_content_index_mode`] settles `auto`.
pub fn content_index_mode() -> ContentIndexMode {
    std::env::var("BIG_SEARCH_CONTENT_INDEX_MODE")
        .ok()
        .and_then(|value| ContentIndexMode::parse(&value))
        .unwrap_or_else(|| read_config().defaults.content_index_mode)
}

/// The detail a new content index gets: `auto` follows the memory this service may use.
pub fn resolved_content_index_mode() -> ResolvedContentIndexMode {
    match content_index_mode() {
        ContentIndexMode::Basic => ResolvedContentIndexMode::Basic,
        ContentIndexMode::Freqs => ResolvedContentIndexMode::Freqs,
        ContentIndexMode::Auto => {
            if low_memory_machine() {
                ResolvedContentIndexMode::Basic
            } else {
                ResolvedContentIndexMode::Freqs
            }
        }
    }
}

pub(crate) fn low_memory_machine() -> bool {
    low_memory_capacity(effective_memory_bytes())
}

fn low_memory_capacity(bytes: Option<u64>) -> bool {
    bytes.is_none_or(|bytes| bytes < LOW_MEMORY_THRESHOLD_BYTES)
}

/// The machine's physical memory. The indexer sizes itself by
/// [`effective_memory_bytes`].
pub fn total_memory_bytes() -> Option<u64> {
    static TOTAL: OnceLock<Option<u64>> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        mem_total_bytes(&text)
    })
}

/// The memory this service may size itself against: physical memory, or less when its
/// cgroup or one above it sets `memory.high` or `memory.max`. `None` when the cgroup
/// cannot be read.
pub fn effective_memory_bytes() -> Option<u64> {
    static CAPACITY: OnceLock<Option<u64>> = OnceLock::new();
    *CAPACITY.get_or_init(|| {
        let mut dir = crate::throttle::own_cgroup_dir()?;
        std::fs::metadata(dir.join("cgroup.controllers")).ok()?;
        let mut limit = total_memory_bytes();
        loop {
            for control in ["memory.high", "memory.max"] {
                let text = std::fs::read_to_string(dir.join(control)).unwrap_or_default();
                if let Some(bytes) = cgroup_limit_bytes(&text) {
                    limit = Some(limit.map_or(bytes, |known| known.min(bytes)));
                }
            }
            if dir == Path::new(crate::throttle::CGROUP_ROOT) || !dir.pop() {
                break;
            }
        }
        limit
    })
}

/// `MemTotal` from `/proc/meminfo`, in bytes. `None` when missing, zero,
/// repeated or not in kB.
fn mem_total_bytes(meminfo: &str) -> Option<u64> {
    let mut values = meminfo
        .lines()
        .filter_map(|line| line.strip_prefix("MemTotal:"));
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let mut fields = value.split_whitespace();
    let kib: u64 = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB") && fields.next().is_none() && kib > 0)
        .then(|| kib.checked_mul(1024))
        .flatten()
}

/// A finite cgroup memory control in bytes; `max` (unlimited) and anything
/// unreadable are `None`.
fn cgroup_limit_bytes(text: &str) -> Option<u64> {
    text.trim().parse().ok()
}

pub fn extract_max_bytes() -> usize {
    let configured_mb = configured_extract_max_mb();
    let mb = if configured_mb > 0 {
        configured_mb
    } else {
        adaptive_extract_max_mb()
    };
    (mb * MIB) as usize
}

/// The cap as the service's `extract-cap:` capability states it.
pub(crate) fn extract_max_mb_label() -> String {
    let configured_mb = configured_extract_max_mb();
    if configured_mb > 0 {
        format!("{configured_mb} MiB")
    } else {
        format!("auto ({} MiB)", adaptive_extract_max_mb())
    }
}

/// Text kept of one file is held in memory, by each reading thread.
const LARGEST_EXTRACT_MB: u64 = 128;

/// The extraction cap asked for, in MiB, up to [`LARGEST_EXTRACT_MB`]; 0 asks for the
/// adaptive one.
fn configured_extract_max_mb() -> u64 {
    env_u64("BIG_SEARCH_EXTRACT_MAX_MB")
        .unwrap_or_else(|| read_config().defaults.extract_max_mb)
        .min(LARGEST_EXTRACT_MB)
}

fn adaptive_extract_max_mb() -> u64 {
    adaptive_extract_max_mb_for(effective_memory_bytes())
}

fn adaptive_extract_max_mb_for(capacity: Option<u64>) -> u64 {
    match capacity {
        Some(bytes) if bytes < 3 * GIB => 4,
        Some(bytes) if bytes < 6 * GIB => 8,
        Some(bytes) if bytes < 12 * GIB => 16,
        Some(_) => 32,
        None => 8,
    }
}

pub(crate) fn text_max_input_bytes() -> u64 {
    env_u64("BIG_SEARCH_TEXT_MAX_MB")
        .unwrap_or_else(|| read_config().defaults.text_max_mb)
        .saturating_mul(MIB)
}

pub fn office_max_input_bytes() -> u64 {
    let configured_mb = configured_office_max_mb();
    let mb = if configured_mb > 0 {
        configured_mb
    } else if low_memory_machine() {
        64
    } else {
        256
    };
    mb.saturating_mul(MIB)
}

/// The office cap asked for, in MiB; 0 asks for the one that fits the machine.
fn configured_office_max_mb() -> u64 {
    env_u64("BIG_SEARCH_OFFICE_MAX_MB").unwrap_or_else(|| read_config().defaults.office_max_mb)
}

pub(crate) fn pdf_max_input_bytes() -> u64 {
    env_u64("BIG_SEARCH_PDF_MAX_MB")
        .unwrap_or_else(|| read_config().defaults.pdf_max_mb)
        .saturating_mul(MIB)
}

pub fn pdf_timeout_secs() -> u64 {
    env_u64("BIG_SEARCH_PDF_TIMEOUT_SECS")
        .unwrap_or_else(|| read_config().defaults.pdf_timeout_secs)
        .max(1)
}

/// Address-space cap of one `pdftotext` run: large scanned PDFs can take hundreds of
/// megabytes, which under the service's memory limit becomes swapping.
pub(crate) fn pdf_memory_limit_bytes() -> u64 {
    let cap_mib: u64 = if low_memory_machine() { 384 } else { 768 };
    cap_mib.saturating_mul(MIB)
}

/// How long a changed file rests before its text is read again, so a document being
/// edited is not read at each save. A content search skips the wait.
pub(crate) fn content_cooldown() -> std::time::Duration {
    let secs = env_u64("BIG_SEARCH_CONTENT_COOLDOWN_SECS")
        .unwrap_or_else(|| read_config().defaults.content_cooldown_secs);
    std::time::Duration::from_secs(secs)
}

/// A variable the tests set to shrink batches and waits. Release builds ignore
/// it; the unit tests a release package runs still read it.
#[cfg(any(test, debug_assertions))]
pub(crate) fn test_seam(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

#[cfg(not(any(test, debug_assertions)))]
pub(crate) fn test_seam(_name: &str) -> Option<String> {
    None
}

fn env_u64(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
}

/// The configuration and what is wrong with its file, read once per process: the
/// service restarts to apply a change.
fn configuration() -> &'static (ConfigFile, Vec<String>) {
    static CONFIGURATION: OnceLock<(ConfigFile, Vec<String>)> = OnceLock::new();
    CONFIGURATION.get_or_init(big_search_config::read_reporting)
}

pub fn read_config() -> &'static ConfigFile {
    &configuration().0
}

/// What is wrong with the configuration file, one line for each fault.
pub fn faults() -> &'static [String] {
    &configuration().1
}

/// Logs what is wrong with the configuration file, before long work depends on it.
pub fn log_faults() {
    for fault in faults() {
        log::warn!("config.toml: {fault}");
    }
}

pub(crate) fn follow_symlinks(defaults: &Defaults) -> bool {
    env_bool("BIG_SEARCH_FOLLOW_LINKS").unwrap_or(defaults.follow_symlinks)
}

/// A boolean variable; `None` when unset or not a boolean.
pub(crate) fn env_bool(name: &str) -> Option<bool> {
    parse_bool(&std::env::var(name).ok()?)
}

/// `1`, `true`, `yes`, `on` or their opposites, in any case.
#[must_use]
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The documented `config.toml`: every key with its default.
const CONFIG_TEMPLATE: &str = "\
# big-search settings. The service applies a change two seconds after the file
# is saved. `big-search config` and the settings window change one setting at a
# time and keep your comments; `big-search config show` prints what is in force.

[defaults]
# Ready-made sets, applied with `big-search config preset NAME`:
#   names-only   names of files and folders only; the smallest index
#   low-memory   contents too, kept small
#   balanced     contents, sized for this machine
#   complete     contents, with more text per file and better ranking
#
# Sizes are in MiB. An automatic one follows the memory the service may use
# (MemoryHigh in big-search.service), not the RAM.
content = true          # read the text inside files
metadata = true         # read the artist and title of music and video, the size of
                        # pictures and the tags you gave a file
names_only = false      # true opens no file, whatever else is set
content_index_mode = \"auto\" # basic knows which files hold a word; freqs also how
                        # often, and ranks better. auto takes basic below 6 GiB,
                        # once, when the index of contents is made
extract_max_mb = 0      # text kept of each file, up to 128. 0 = automatic, 4 to 32
text_max_mb = 0         # largest plain text file read. 0 = any size
office_max_mb = 0       # largest office document read. 0 = automatic, 64 or 256
pdf_max_mb = 0          # largest PDF read. 0 = any size
pdf_timeout_secs = 5    # seconds of work for one PDF; the text read by then is kept
content_cooldown_secs = 900 # seconds a changed file rests before its text is read
                        # again, so one being edited is not read at each save. A
                        # search of contents does not wait
follow_symlinks = false # also index the folders that links in the home folder lead to
symlink_policy = \"personal-local\" # personal-local follows a link only to what looks
                        # like personal data; local-exact, to any local folder

# The folders to index: with none listed, the home folder. Once one is listed,
# home has to be listed too.
#
# A [[source]] may set content, metadata, follow_symlinks and symlink_policy for
# itself. One marked removable or network stays in the search while it is away,
# shown with the name of its disk, and follows links only when it says so itself.
#
# Examples to uncomment and adapt:
#
# [[source]]
# path = \"/home/me\"
# name = \"Home\"
#
# [[source]]
# path = \"/mnt/OldHome\"
# name = \"Old Home\"
# content = false        # names only
#
# [[source]]
# path = \"/home/me/WindowsDiskLink\"
# name = \"Windows personal files\"
# follow_symlinks = true # the personal folders under Users, not Windows itself
#
# [[source]]
# path = \"/run/media/me/BACKUP\"
# name = \"Backup USB\"
# removable = true
#
# [[source]]
# path = \"/mnt/nas/photos\"
# name = \"NAS Photos\"
# network = true

# Where files came from: the site of a download, the disk of a copy.
# [origin]
# enabled = true          # remember where files came from
# browser_history = false # also read the download lists of Chromium-based browsers

# Earlier versions of your documents, on a disk that can share blocks (Btrfs, XFS).
# [history]
# enabled = true          # keep earlier versions
# keep_versions = 10      # most versions of a document, half of them for the last day
# keep_days = 30          # days a version is kept after a newer one replaced it
# max_total_gib = 0       # disk they may use, in GiB. 0 = a twentieth of it, at most 10
# skip_git_repositories = true # keep none inside a git or jj work tree
# respect_gitignore = true     # otherwise skip there what .gitignore excludes
";

/// Writes the documented `config.toml` unless a file is there.
pub fn seed_config_template() -> std::io::Result<()> {
    big_search_config::seed(&crate::paths::config_file(), CONFIG_TEMPLATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgroup_capacity_sets_low_memory_defaults() {
        // A large machine whose service may use 768 MiB.
        let capacity = [64 * GIB, 768 * MIB, GIB].into_iter().min();
        assert!(low_memory_capacity(capacity));
        assert_eq!(adaptive_extract_max_mb_for(capacity), 4);
        assert_eq!(adaptive_extract_max_mb_for(Some(4 * GIB)), 8);
        assert_eq!(adaptive_extract_max_mb_for(Some(8 * GIB)), 16);
        assert_eq!(adaptive_extract_max_mb_for(Some(64 * GIB)), 32);
    }

    #[test]
    fn untrusted_memory_readings_are_rejected() {
        assert_eq!(
            mem_total_bytes("MemTotal: 1024 kB\nMemFree: 4 kB\n"),
            Some(1_048_576)
        );
        for text in [
            "",
            "MemTotal: 0 kB",
            "MemTotal: bad kB",
            "MemTotal: 50 MB",
            "MemTotal: 18446744073709551615 kB",
            "MemTotal: 1 kB\nMemTotal: 2 kB",
        ] {
            assert_eq!(mem_total_bytes(text), None, "{text}");
        }
        assert_eq!(cgroup_limit_bytes("536870912\n"), Some(512 * MIB));
        assert_eq!(cgroup_limit_bytes("max\n"), None);
        assert_eq!(cgroup_limit_bytes(""), None);
    }

    #[test]
    fn unknown_capacity_preserves_conservative_search_defaults() {
        assert!(super::low_memory_capacity(None));
        assert!(super::low_memory_capacity(Some(0)));
        assert_eq!(super::adaptive_extract_max_mb_for(None), 8);
    }

    #[test]
    fn stated_extract_cap_is_applied() {
        let _lock = crate::test_env::env_lock();
        for (asked, applied) in [("7", 7), ("500", 128)] {
            let _cap = crate::test_env::EnvVarGuard::set("BIG_SEARCH_EXTRACT_MAX_MB", asked);
            assert_eq!(super::extract_max_bytes(), applied << 20);
            assert_eq!(super::extract_max_mb_label(), format!("{applied} MiB"));
        }
    }

    #[test]
    fn environment_booleans_accept_on_off() {
        // A name nothing else reads: a content test running beside this one must not
        // see extraction turned off.
        const NAME: &str = "BIG_SEARCH_TEST_BOOL";
        let _lock = crate::test_env::env_lock();
        for (value, expected) in [
            ("0", Some(false)),
            ("yes", Some(true)),
            ("False", Some(false)),
            ("maybe", None),
        ] {
            let _value = crate::test_env::EnvVarGuard::set(NAME, value);
            assert_eq!(env_bool(NAME), expected, "{value}");
        }
    }
}
