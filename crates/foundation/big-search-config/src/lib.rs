//! The big-search configuration file, `$XDG_CONFIG_HOME/big-search/config.toml`: what
//! it says, and how to change it.
//!
//! The service reads it; `big-search config` and the desktop's settings window write
//! it, and both sides share this one description. The service never writes it: every
//! change comes from a tool the person started.
//!
//! - Comments, layout, line endings, permissions and a symbolic link to the file
//!   survive a change.
//! - A file that cannot be read, or that does not parse, is an error and stays as it
//!   is.
//! - Writers take a lock beside the file, so two at once keep both changes, and a
//!   reader sees the old file or the new one.
//! - An edit is made by line, and kept only when TOML then reads the file the way the
//!   request asked.
//!
//! A file without a `[[source]]` block means the home folder alone. So [`add_source`]
//! writes the home folder beside the first folder added, and [`remove_source`] refuses
//! to take out the last one.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::DeserializeOwned;

mod edit;
pub use edit::{
    add_source, apply_preset, remove_source, seed, set_defaults, set_history, set_origin,
    set_source_content, string_literal, write_atomically,
};

/// What the file says. Missing pieces read as their defaults.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(default)]
pub struct SearchConfig {
    /// The `[defaults]` block.
    pub defaults: Defaults,
    /// The `[origin]` block.
    pub origin: Origin,
    /// The `[history]` block.
    pub history: FileHistory,
    /// The `[[source]]` blocks, in file order. None means the home folder.
    #[serde(rename = "source")]
    pub sources: Vec<SourceEntry>,
}

/// Settings that apply to every source unless it says otherwise. The field names are
/// the file's keys: renaming one changes what existing files mean.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Defaults {
    /// Read the text inside files, not only their names.
    pub content: bool,
    /// Read the details a file of up to 64 MiB carries (its kind, how long a video
    /// runs, how large a picture is), and the tags of a file of any size.
    pub metadata: bool,
    /// Index names only, whatever else is set: no file is opened.
    pub names_only: bool,
    /// How much detail the content index keeps per word.
    pub content_index_mode: ContentIndexMode,
    /// Most text kept per file, in MiB; 0 follows the memory the service may use.
    pub extract_max_mb: u64,
    /// Largest plain-text file read, in MiB; 0 reads any size.
    pub text_max_mb: u64,
    /// Largest office document read, in MiB; 0 follows the memory the service may use.
    pub office_max_mb: u64,
    /// Largest PDF read, in MiB; 0 reads any size.
    pub pdf_max_mb: u64,
    /// Seconds of work (CPU time at full clock) one PDF may take to read; the text
    /// read by then is kept.
    pub pdf_timeout_secs: u64,
    /// Seconds a changed file rests before its text is read again, so a document being
    /// edited is not read at each save.
    pub content_cooldown_secs: u64,
    /// Also index the folders a symbolic link in the home folder points at.
    pub follow_symlinks: bool,
    /// Which link targets `follow_symlinks` follows.
    pub symlink_policy: SymlinkPolicy,
}

impl Default for Defaults {
    fn default() -> Self {
        Self {
            content: true,
            metadata: false,
            names_only: false,
            content_index_mode: ContentIndexMode::Auto,
            extract_max_mb: 0,
            text_max_mb: 0,
            office_max_mb: 0,
            pdf_max_mb: 0,
            pdf_timeout_secs: 5,
            content_cooldown_secs: 900,
            follow_symlinks: false,
            symlink_policy: SymlinkPolicy::PersonalLocal,
        }
    }
}

/// Whether the service remembers where files came from, and from which evidence.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Origin {
    /// Remember where files came from.
    pub enabled: bool,
    /// Also read the download list that Chromium-based browsers keep. Off by
    /// default: that list is the browser's.
    pub browser_history: bool,
}

impl Default for Origin {
    fn default() -> Self {
        Self {
            enabled: true,
            browser_history: false,
        }
    }
}

/// Whether the service keeps earlier versions of documents, and how many.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct FileHistory {
    /// Keep earlier versions, where the filesystem supports it.
    pub enabled: bool,
    /// Most versions kept of a document, at most half of them for the last day. The
    /// thinning by age usually keeps fewer.
    pub keep_versions: u32,
    /// Days a version is kept after a newer one replaced it.
    pub keep_days: u32,
    /// Most disk all versions may take, in GiB; 0 takes a twentieth of the disk, at
    /// most 10 GiB.
    pub max_total_gib: u64,
    /// Keep nothing inside a git or Jujutsu work tree: its history already holds every
    /// committed state, and a branch switch would turn thousands of files into
    /// versions.
    pub skip_git_repositories: bool,
    /// When work trees are not skipped, still skip what their `.gitignore` files
    /// exclude.
    pub respect_gitignore: bool,
}

impl Default for FileHistory {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_versions: 10,
            keep_days: 30,
            max_total_gib: 0,
            skip_git_repositories: true,
            respect_gitignore: true,
        }
    }
}

/// The most bytes the versions may take on a disk of `disk_bytes`: `configured_gib`, or
/// for 0 a twentieth of the disk and at most 10 GiB.
#[must_use]
pub fn history_budget_bytes(configured_gib: u64, disk_bytes: u64) -> u64 {
    const GIB: u64 = 1 << 30;
    if configured_gib > 0 {
        return configured_gib.saturating_mul(GIB);
    }
    (disk_bytes / 20).min(10 * GIB)
}

/// How much detail the content index keeps per word.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ContentIndexMode {
    /// Which files hold the word. The smallest index.
    Basic,
    /// How often each word appears too, which ranks results better.
    Freqs,
    /// Decide by the memory the service may use.
    ///
    /// A value this build does not know reads as this one, so a choice another build
    /// added does not cost the rest of `[defaults]`; serde wants that variant last.
    #[default]
    #[serde(other)]
    Auto,
}

impl ContentIndexMode {
    /// The value written in the file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Basic => "basic",
            Self::Freqs => "freqs",
        }
    }

    /// The mode of this name, or `None` for an unknown one.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Auto, Self::Basic, Self::Freqs]
            .into_iter()
            .find(|mode| mode.as_str() == value)
    }
}

/// Which symbolic links inside a source are followed.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SymlinkPolicy {
    /// Follow a link to any local folder. Network and virtual file systems are
    /// still skipped.
    LocalExact,
    /// Follow a link only to a local folder that looks like the person's own data, such
    /// as the documents of another system's user.
    ///
    /// A value this build does not know reads as this one; serde wants that variant
    /// last.
    #[default]
    #[serde(other)]
    PersonalLocal,
}

impl SymlinkPolicy {
    /// The value written in the file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LocalExact => "local-exact",
            Self::PersonalLocal => "personal-local",
        }
    }

    /// The policy of this name, or `None` for an unknown one.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        [Self::LocalExact, Self::PersonalLocal]
            .into_iter()
            .find(|policy| policy.as_str() == value)
    }
}

/// One `[[source]]` block: a folder to index, and what to read in it.
#[derive(Debug, Default, Clone, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct SourceEntry {
    /// The folder.
    pub path: PathBuf,
    /// The name shown for the folder. Without one, the disk label or the
    /// folder's own name.
    pub name: Option<String>,
    /// Overrides [`Defaults::content`] for this folder.
    pub content: Option<bool>,
    /// Overrides [`Defaults::metadata`] for this folder.
    pub metadata: Option<bool>,
    /// Overrides [`Defaults::follow_symlinks`] for this folder; on removable media
    /// and network folders, only this one follows links.
    pub follow_symlinks: Option<bool>,
    /// Overrides [`Defaults::symlink_policy`] for this folder.
    pub symlink_policy: Option<SymlinkPolicy>,
    /// A disk that comes and goes: its entries are kept while it is unplugged.
    pub removable: bool,
    /// A folder on another machine: its entries are kept while it is away.
    pub network: bool,
}

impl SourceEntry {
    /// A source at `path` with the settings of [`Defaults`].
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            ..Self::default()
        }
    }
}

/// Where the file is.
///
/// # Errors
///
/// When the account has no home folder, as for [`home_dir`].
pub fn path() -> io::Result<PathBuf> {
    Ok(config_home()?.join("big-search").join("config.toml"))
}

/// `$XDG_CONFIG_HOME`, or `~/.config` when it is unset, empty or relative: the XDG
/// specification has a relative value ignored.
///
/// # Errors
///
/// When the variable names no folder and the account has no home folder.
pub fn config_home() -> io::Result<PathBuf> {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|value| Path::new(value).is_absolute()) {
        Some(dir) => Ok(PathBuf::from(dir)),
        None => Ok(home_dir()?.join(".config")),
    }
}

/// The person's home folder, which the service indexes when the file lists no folder.
///
/// # Errors
///
/// When neither `$HOME` nor the account names an absolute folder. No other folder can
/// stand in for it: the service would index that one.
pub fn home_dir() -> io::Result<PathBuf> {
    std::env::home_dir()
        .filter(|home| home.is_absolute())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "HOME does not name an absolute folder",
            )
        })
}

/// What the file says now, as [`read_reporting`] reads it.
#[must_use]
pub fn read() -> SearchConfig {
    read_reporting().0
}

/// What the file says now, and what is wrong with it, one line for each fault. A
/// missing file reads as the defaults, and is not created.
///
/// Of a malformed file, each table that parses on its own (`[defaults]`, `[origin]`,
/// `[history]`, every `[[source]]`) is kept, and the others read as the defaults with
/// origins and earlier versions off. Of a file that cannot be read, both are off.
#[must_use]
pub fn read_reporting() -> (SearchConfig, Vec<String>) {
    match path().and_then(|path| text_at(&path)) {
        Ok(Some(text)) => (read_text(&text), faults(&text)),
        Ok(None) => (SearchConfig::default(), Vec::new()),
        Err(error) => (
            unreadable(),
            vec![format!(
                "the file cannot be read ({error}): origins and versions are off"
            )],
        ),
    }
}

/// The text at `path`, or `None` when nothing is there. A link whose target is
/// away is an error: what the person set is unknown, not absent.
fn text_at(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(error) => Err(error),
    }
}

/// What is wrong with `text`: where it does not parse, each name this build
/// does not know, and each choice that reads as the default for the same reason.
fn faults(text: &str) -> Vec<String> {
    let mut faults = Vec::new();
    if let Err(error) = parse(text) {
        faults.push(format!(
            "{error}: only the tables that read are used, origins and versions are off without theirs"
        ));
    }
    let Ok(file) = text.parse::<toml::Table>() else {
        return faults;
    };
    for (name, value) in &file {
        let block_faults = match (name.as_str(), value) {
            ("defaults", toml::Value::Table(block)) => {
                block_faults::<Defaults>("[defaults]", block)
            }
            ("origin", toml::Value::Table(block)) => block_faults::<Origin>("[origin]", block),
            ("history", toml::Value::Table(block)) => {
                block_faults::<FileHistory>("[history]", block)
            }
            ("source", toml::Value::Array(blocks)) => blocks
                .iter()
                .filter_map(toml::Value::as_table)
                .flat_map(|block| block_faults::<SourceEntry>("[[source]]", block))
                .collect(),
            _ if knows::<SearchConfig>(name) => Vec::new(),
            _ => vec![format!("{name:?} is not a table of this file")],
        };
        faults.extend(block_faults);
    }
    faults
}

/// The faults of the block under `header`, which reads as a `Block`.
fn block_faults<Block: DeserializeOwned>(header: &str, block: &toml::Table) -> Vec<String> {
    block
        .iter()
        .filter_map(|(key, value)| {
            if !knows::<Block>(key) {
                return Some(format!("{key:?} is not a setting of {header}"));
            }
            let choice = value.as_str()?;
            let known = match key.as_str() {
                "content_index_mode" => ContentIndexMode::parse(choice).is_some(),
                "symlink_policy" => SymlinkPolicy::parse(choice).is_some(),
                _ => true,
            };
            (!known).then(|| {
                format!(
                    "{key} = {} is not a known value and reads as the default",
                    string_literal(choice)
                )
            })
        })
        .collect()
}

/// Whether `Block` has a field `key`. Serde skips a name it does not know, and no
/// setting takes a negative number, so only a known name refuses one.
fn knows<Block: DeserializeOwned>(key: &str) -> bool {
    toml::Table::from_iter([(key.to_owned(), toml::Value::Integer(-1))])
        .try_into::<Block>()
        .is_err()
}

/// What `text` says or, when the whole does not parse, what its tables say on their
/// own.
fn read_text(text: &str) -> SearchConfig {
    parse(text).unwrap_or_else(|_| salvage(text))
}

/// The defaults with everything that records something about the person off: what a
/// file means when what it says cannot be known.
fn unreadable() -> SearchConfig {
    SearchConfig {
        origin: Origin {
            enabled: false,
            browser_history: false,
        },
        history: FileHistory {
            enabled: false,
            ..FileHistory::default()
        },
        ..SearchConfig::default()
    }
}

/// The tables of a malformed file that still parse on their own.
fn salvage(text: &str) -> SearchConfig {
    let mut config = unreadable();
    let Ok(table) = text.parse::<toml::Table>() else {
        return config;
    };
    if let Some(Ok(defaults)) = table.get("defaults").map(|value| value.clone().try_into()) {
        config.defaults = defaults;
    }
    if let Some(Ok(origin)) = table.get("origin").map(|value| value.clone().try_into()) {
        config.origin = origin;
    }
    if let Some(Ok(history)) = table.get("history").map(|value| value.clone().try_into()) {
        config.history = history;
    }
    if let Some(toml::Value::Array(sources)) = table.get("source") {
        config.sources = sources
            .iter()
            .filter_map(|source| source.clone().try_into().ok())
            .collect();
    }
    config
}

fn parse(text: &str) -> Result<SearchConfig, toml::de::Error> {
    toml::from_str(text)
}

/// The named amounts of work the settings window offers. Each sets several keys
/// together.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    /// Names of files and folders only.
    NamesOnly,
    /// Contents too, kept small, for a machine with little memory.
    Light,
    /// Contents, with the machine deciding the detail. The recommended one.
    Balanced,
    /// Everything, with more detail kept.
    Complete,
}

impl Preset {
    /// The name the `big-search config preset` command uses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NamesOnly => "names-only",
            Self::Light => "low-memory",
            Self::Balanced => "balanced",
            Self::Complete => "complete",
        }
    }

    /// The preset of this name, or `None` for an unknown one.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::all()
            .into_iter()
            .find(|preset| preset.as_str() == name)
    }

    /// Every preset, in the order a person reads them: least work first.
    #[must_use]
    pub const fn all() -> [Self; 4] {
        [Self::NamesOnly, Self::Light, Self::Balanced, Self::Complete]
    }
}

/// The preset these settings are, or `None` for a mixture of the person's own.
///
/// Only the keys that tell the presets apart are compared: the file's defaults leave
/// `metadata` off and most presets turn it on, so a new installation would otherwise
/// match none.
#[must_use]
pub fn preset_of(defaults: &Defaults) -> Option<Preset> {
    Preset::all().into_iter().find(|preset| {
        let mut candidate = defaults.clone();
        apply_preset_in_memory(&mut candidate, *preset);
        distinguishing(&candidate) == distinguishing(defaults)
    })
}

/// The values that separate one preset from another.
fn distinguishing(defaults: &Defaults) -> (bool, ContentIndexMode, u64, u64, u64) {
    (
        defaults.names_only,
        defaults.content_index_mode,
        defaults.extract_max_mb,
        defaults.office_max_mb,
        defaults.pdf_timeout_secs,
    )
}

/// Apply a preset to settings in memory, as [`apply_preset`] does to the file.
pub fn apply_preset_in_memory(defaults: &mut Defaults, preset: Preset) {
    let (names_only, content_index_mode, extract_max_mb) = match preset {
        Preset::NamesOnly => (true, ContentIndexMode::Basic, 0),
        Preset::Light => (false, ContentIndexMode::Basic, 4),
        Preset::Balanced => (false, ContentIndexMode::Auto, 0),
        Preset::Complete => (false, ContentIndexMode::Freqs, 32),
    };
    defaults.names_only = names_only;
    defaults.content = !names_only;
    defaults.metadata = !names_only;
    defaults.content_index_mode = content_index_mode;
    defaults.extract_max_mb = extract_max_mb;
    let (office_max_mb, pdf_timeout_secs) = match preset {
        // The limits on contents stay for the day contents are read again.
        Preset::NamesOnly => return,
        Preset::Light => (64, 5),
        Preset::Balanced => (0, 5),
        Preset::Complete => (512, 10),
    };
    defaults.text_max_mb = 0;
    defaults.office_max_mb = office_max_mb;
    defaults.pdf_max_mb = 0;
    defaults.pdf_timeout_secs = pdf_timeout_secs;
}

#[cfg(test)]
mod tests;
