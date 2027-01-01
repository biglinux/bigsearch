//! The folders to index and what each one asks for, read once from the
//! configuration, and which paths a client may ask the service to read. A source
//! carries its file system's identity, so a hit on an unplugged one is still found
//! and names its device.
use crate::{paths, settings};
use big_search_config::{Defaults, SourceEntry as SourceConfiguration};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// A folder to index, its links resolved, and what is read from its files.
#[derive(Debug, Clone)]
pub struct Source {
    pub path: PathBuf,
    /// The file system's UUID, or the path when it has none.
    pub id: String,
    /// The configured name, or the file system's label, or the folder's name.
    pub name: String,
    pub content: bool,
    pub metadata: bool,
    pub removable: bool,
    pub network: bool,
}

impl Source {
    pub(crate) fn retained_when_unavailable(&self) -> bool {
        self.removable || self.network
    }

    /// Whether its folder can be read. An unplugged disk or an unmounted share may leave
    /// its folder empty, and its rows are kept.
    pub(crate) fn is_available(&self) -> bool {
        std::fs::read_dir(&self.path)
            .is_ok_and(|mut entries| !self.retained_when_unavailable() || entries.next().is_some())
    }

    /// Whether files may change in it unseen by this machine: marked removable or
    /// network, on such a mount, or holding one the walk reaches.
    pub fn is_detachable(&self, scope: &crate::scan::Scope) -> bool {
        self.retained_when_unavailable() || crate::mounts::detachable(&self.path, scope)
    }
}

/// Longest path first, so the first source that holds a path is its owner.
pub struct Sources {
    list: Vec<Source>,
}

impl Sources {
    /// Read the configuration; when it names no source, the home folder is one.
    pub fn load() -> Self {
        let config_file = settings::read_config();
        let default_follow = settings::follow_symlinks(&config_file.defaults);
        let raw = if config_file.sources.is_empty() {
            default_sources()
        } else {
            config_file.sources.clone()
        };

        Self::from_entries(raw, &config_file.defaults, |entry| {
            expand_source_configuration(entry, &config_file.defaults, default_follow)
        })
    }

    /// The configured folders, and those that `expand` finds through their links outside
    /// all of them: what a configured folder asks for, or leaves out, holds in all of it.
    fn from_entries(
        entries: Vec<SourceConfiguration>,
        defaults: &Defaults,
        expand: impl Fn(SourceConfiguration) -> Vec<SourceConfiguration>,
    ) -> Self {
        let mut list: Vec<Source> = entries
            .iter()
            .map(|entry| resolve(entry.clone(), defaults))
            .collect();
        let linked: Vec<Source> = entries
            .into_iter()
            .flat_map(expand)
            .map(|root| resolve(root, defaults))
            .filter(|root| {
                !list
                    .iter()
                    .any(|folder| root.path.starts_with(&folder.path))
            })
            .collect();
        list.extend(linked);
        let mut seen = HashSet::new();
        list.retain(|source| seen.insert(source.path.clone()));
        list.sort_by_key(|s| std::cmp::Reverse(s.path.as_os_str().len()));
        Self { list }
    }

    pub fn all(&self) -> &[Source] {
        &self.list
    }

    /// The innermost source holding `path`. A path with `..` has none: `starts_with`
    /// does not resolve it, so `<source>/..` would pass for a path inside the source.
    pub(crate) fn owner(&self, path: &Path) -> Option<&Source> {
        if path.components().any(|part| part == Component::ParentDir) {
            return None;
        }
        self.list.iter().find(|s| path.starts_with(&s.path))
    }

    /// The sources inside `folder`, itself left out, innermost first.
    pub(crate) fn below(&self, folder: &Path) -> impl DoubleEndedIterator<Item = &Source> {
        self.list
            .iter()
            .filter(move |source| source.path != folder && source.path.starts_with(folder))
    }

    /// The catalogue key of a path a client asks the service to read: its links
    /// resolved as far as it exists, so a file has one key however it is spelled.
    ///
    /// `None` when that lies outside every source, or a lookup fails for more than a
    /// missing component. The sources stay as resolved at load, so replacing one by a
    /// link leads nowhere new.
    pub fn resolved_client_path(&self, path: &Path) -> Option<PathBuf> {
        let spelled = normalized_client_path(path)?;
        let mut existing = spelled.as_path();
        let resolved = loop {
            match std::fs::canonicalize(existing) {
                Ok(resolved) => break resolved,
                // Missing, and no dangling link, which could lead outside once its
                // target appears.
                Err(error)
                    if crate::paths::is_absent(error.kind())
                        && std::fs::symlink_metadata(existing).is_err() =>
                {
                    existing = existing.parent()?;
                }
                Err(_) => return None,
            }
        };
        let key = crate::paths::after_rename(&spelled, existing, &resolved)?;
        self.list
            .iter()
            .any(|source| key.starts_with(&source.path))
            .then_some(key)
    }

    /// The key of the rows kept about a client's path: [`Self::resolved_client_path`]
    /// inside a source, otherwise the path as spelled, whose source may be gone. `None`
    /// when relative or holding `..`.
    pub(crate) fn client_row_key(&self, path: &Path) -> Option<PathBuf> {
        self.resolved_client_path(path)
            .or_else(|| normalized_client_path(path))
    }
}

/// The refusal of a client's path that is relative, holds `..` or must be in a source and
/// is in none.
#[derive(Debug)]
pub(crate) struct OutsideSources {
    pub(crate) path: PathBuf,
    pub(crate) why: &'static str,
}

impl std::fmt::Display for OutsideSources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.path.display(), self.why)
    }
}

impl std::error::Error for OutsideSources {}

/// The sources, resolved once per process.
pub fn configured() -> &'static Sources {
    static SOURCES: OnceLock<Sources> = OnceLock::new();
    SOURCES.get_or_init(Sources::load)
}

/// The sources that can be read now, longest path first.
pub fn available() -> Vec<&'static Source> {
    configured()
        .all()
        .iter()
        .filter(|source| source.is_available())
        .collect()
}

/// Whether to read the `(content, metadata)` of `path`; both default to on under no
/// source.
pub(crate) fn policy_for(path: &Path) -> (bool, bool) {
    if settings::names_only() {
        return (false, false);
    }
    let (content, metadata) = configured()
        .owner(path)
        .map(|s| (s.content, s.metadata))
        .unwrap_or((true, true));
    (
        settings::content_or(content),
        settings::metadata_or(metadata),
    )
}

/// Whether a path is on a source kept in the catalogue while it is unplugged, answered
/// once per source: [`Source::is_available`] reads a folder.
#[derive(Default)]
pub(crate) struct OfflineSources {
    /// A source's folder to whether it is unplugged. Two folders of one disk are two
    /// sources.
    unplugged: HashMap<PathBuf, bool>,
}

impl OfflineSources {
    pub(crate) fn is_retained_offline(&mut self, path: &Path) -> bool {
        configured()
            .owner(path)
            .is_some_and(|source| self.keeps_unplugged(source))
    }

    /// The unplugged sources kept in the catalogue below `folder`. No other source is
    /// asked: a share whose server is gone may never answer.
    pub(crate) fn below(&mut self, folder: &Path) -> Vec<PathBuf> {
        configured()
            .below(folder)
            .filter(|source| self.keeps_unplugged(source))
            .map(|source| source.path.clone())
            .collect()
    }

    fn keeps_unplugged(&mut self, source: &Source) -> bool {
        // A file missing from any other source is a deleted one.
        source.retained_when_unavailable()
            && *self
                .unplugged
                .entry(source.path.clone())
                .or_insert_with(|| !source.is_available())
    }
}

/// The name of the source holding `path`, stored with it so that a hit on an
/// unplugged disk says where it is; empty without one.
pub(crate) fn name_of(path: &Path) -> String {
    configured()
        .owner(path)
        .map(|s| s.name.clone())
        .unwrap_or_default()
}

/// `path` as the catalogue spells it, with no `.` and no repeated or trailing `/`.
/// `None` when relative or holding `..`.
pub fn normalized_client_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    Some(path.components().collect())
}

fn default_sources() -> Vec<SourceConfiguration> {
    vec![SourceConfiguration::new(paths::home_dir())]
}

fn expand_source_configuration(
    source_configuration: SourceConfiguration,
    defaults: &Defaults,
    default_follow: bool,
) -> Vec<SourceConfiguration> {
    // Whoever wrote a removable disk or a share chose its links: followed only when
    // its own source says so.
    let written_elsewhere = source_configuration.removable || source_configuration.network;
    let follow = source_configuration
        .follow_symlinks
        .unwrap_or(default_follow && !written_elsewhere);
    let policy = source_configuration
        .symlink_policy
        .unwrap_or(defaults.symlink_policy);
    crate::scan_roots::resolve_roots_with_policy(
        std::slice::from_ref(&source_configuration.path),
        follow,
        policy,
    )
    .into_iter()
    .map(|path| SourceConfiguration {
        path,
        name: source_configuration.name.clone(),
        content: source_configuration.content,
        metadata: source_configuration.metadata,
        follow_symlinks: Some(false),
        symlink_policy: Some(policy),
        removable: source_configuration.removable,
        network: source_configuration.network,
    })
    .collect()
}

fn resolve(source_configuration: SourceConfiguration, defaults: &Defaults) -> Source {
    let path = crate::scan_roots::resolved(&source_configuration.path);
    let (uuid, label) = device_uuid_label(&path);
    let id = uuid.unwrap_or_else(|| path.to_string_lossy().into_owned());
    let name = source_configuration.name.or(label).unwrap_or_else(|| {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned())
    });
    Source {
        path,
        id,
        name,
        content: source_configuration.content.unwrap_or(defaults.content),
        metadata: source_configuration.metadata.unwrap_or(defaults.metadata),
        removable: source_configuration.removable,
        network: source_configuration.network,
    }
}

fn device_uuid_label(path: &Path) -> (Option<String>, Option<String>) {
    crate::mounts::mount_for(path).map_or((None, None), |mount| {
        crate::mounts::uuid_label(&mount.source)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(path: &str, content: bool) -> Source {
        Source {
            path: PathBuf::from(path),
            id: path.into(),
            name: path.into(),
            content,
            metadata: true,
            removable: false,
            network: false,
        }
    }

    #[test]
    fn owner_matches_longest_prefix() {
        // Longest path first, as `Sources::load` sorts them.
        let sources = Sources {
            list: vec![src("/home/u/code", false), src("/home/u", true)],
        };
        assert_eq!(
            sources.owner(Path::new("/home/u/code/x.rs")).unwrap().path,
            PathBuf::from("/home/u/code")
        );
        assert_eq!(
            sources.owner(Path::new("/home/u/doc.txt")).unwrap().path,
            PathBuf::from("/home/u")
        );
        assert!(sources.owner(Path::new("/etc/x")).is_none());
        assert_eq!(
            sources
                .owner(Path::new("/home/u/code/x.rs"))
                .map(|source| source.content),
            Some(false)
        );
    }

    /// Two folders of one disk have its id, and only one of them is unmounted.
    #[test]
    fn folders_of_a_disk_answer_apart() {
        let dir = crate::test_env::scratch_dir("bs-sources-one-disk");
        let mut offline = OfflineSources::default();
        for (name, unplugged) in [("mounted", false), ("unmounted", true)] {
            let path = dir.join(name);
            std::fs::create_dir(&path).unwrap();
            if !unplugged {
                std::fs::write(path.join("a.txt"), "x").unwrap();
            }
            let source = Source {
                id: "disk".into(),
                removable: true,
                ..src(path.to_str().unwrap(), true)
            };
            assert_eq!(offline.keeps_unplugged(&source), unplugged, "{name}");
        }
    }

    /// The reindex, origin and versions requests trust this answer to keep a client's
    /// path inside the sources.
    #[test]
    fn owner_refuses_parent_components() {
        let sources = Sources {
            list: vec![src("/home/u/docs", true)],
        };
        for path in [
            "/home/u/docs/..",
            "/home/u/docs/../../../etc",
            "/home/u/docs/a/../../b",
        ] {
            assert!(sources.owner(Path::new(path)).is_none(), "{path}");
        }
        assert!(sources.owner(Path::new("/home/u/docs/a..b")).is_some());
    }

    /// A source `src` holding `docs/a.txt`, beside `outside` holding `secret.txt` and
    /// `sub/`.
    fn client_path_fixture(name: &str) -> (crate::test_env::ScratchDir, PathBuf, Sources) {
        let scratch = crate::test_env::scratch_dir(name);
        let base = std::fs::canonicalize(&scratch).unwrap();
        let source = base.join("src");
        let outside = base.join("outside");
        std::fs::create_dir_all(source.join("docs")).unwrap();
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(source.join("docs/a.txt"), "a").unwrap();
        std::fs::write(outside.join("secret.txt"), "s").unwrap();
        let sources = Sources {
            list: vec![src(source.to_str().unwrap(), true)],
        };
        (scratch, base, sources)
    }

    #[test]
    fn client_paths_resolved_inside_sources() {
        let (_scratch, base, sources) = client_path_fixture("bs-client-path");
        let source = base.join("src");
        let outside = base.join("outside");
        std::os::unix::fs::symlink(&outside, source.join("out")).unwrap();
        std::os::unix::fs::symlink(source.join("docs"), source.join("inner")).unwrap();
        std::os::unix::fs::symlink(&source, base.join("via")).unwrap();
        std::os::unix::fs::symlink(outside.join("later"), source.join("dangling")).unwrap();
        // A file where a folder was.
        std::fs::write(source.join("docs/proj"), "p").unwrap();
        let docs = source.join("docs");
        let text = |path: &Path| path.to_str().unwrap().to_owned();
        let accepted = [
            (text(&docs.join("a.txt")), docs.join("a.txt")),
            (format!("{}/./a.txt", text(&docs)), docs.join("a.txt")),
            (format!("{}//a.txt", text(&docs)), docs.join("a.txt")),
            (format!("{}/", text(&docs)), docs.clone()),
            (text(&source.join("inner/a.txt")), docs.join("a.txt")),
            (text(&base.join("via/docs")), docs.clone()),
            (text(&docs.join("gone/new.txt")), docs.join("gone/new.txt")),
            (text(&docs.join("proj/sub")), docs.join("proj/sub")),
            (text(&source), source.clone()),
        ];
        // Compared as text: `Path` equality ignores a trailing `/`.
        for (asked, key) in &accepted {
            assert_eq!(
                sources
                    .resolved_client_path(Path::new(asked))
                    .as_deref()
                    .and_then(Path::to_str),
                key.to_str(),
                "{asked}"
            );
        }
        let refused = [
            "src/docs/a.txt".to_owned(),
            format!("{}/..", text(&source)),
            format!("{}/../a.txt", text(&docs)),
            format!("{}/", text(&source.join("out"))),
            text(&source.join("out/sub")),
            text(&source.join("out/secret.txt")),
            text(&source.join("dangling/x.txt")),
            text(&outside.join("secret.txt")),
            text(&base),
        ];
        for asked in &refused {
            assert_eq!(
                sources.resolved_client_path(Path::new(asked)),
                None,
                "{asked}"
            );
        }
    }

    #[test]
    fn replaced_source_leads_nowhere_new() {
        let (_scratch, base, sources) = client_path_fixture("bs-client-replaced");
        let source = base.join("src");
        let outside = base.join("outside");
        std::fs::rename(&source, base.join("src.old")).unwrap();
        std::os::unix::fs::symlink(&outside, &source).unwrap();
        for asked in [outside.join("secret.txt"), source.join("secret.txt")] {
            assert_eq!(sources.resolved_client_path(&asked), None, "{asked:?}");
        }
        // The rows of a file once there are still found.
        assert_eq!(
            sources.client_row_key(&source.join("docs/a.txt")),
            Some(source.join("docs/a.txt"))
        );
    }

    #[test]
    fn client_spelling_normalized() {
        for (asked, key) in [
            ("/home/u/docs/./a.txt", Some("/home/u/docs/a.txt")),
            ("//home/u//docs/", Some("/home/u/docs")),
            ("/home/u/docs/../a.txt", None),
            ("home/u/a.txt", None),
            ("", None),
        ] {
            assert_eq!(
                normalized_client_path(Path::new(asked))
                    .as_deref()
                    .and_then(Path::to_str),
                key,
                "{asked}"
            );
        }
    }

    /// The unread folder links to its parent, which takes its place among its own roots.
    #[test]
    fn configured_folder_outranks_a_link() {
        let scratch = crate::test_env::scratch_dir("bs-sources-linked");
        let base = std::fs::canonicalize(&scratch).unwrap();
        let (home, data, other) = (base.join("home"), base.join("data"), base.join("other"));
        let private = data.join("private");
        let mut unread = SourceConfiguration::new(private.clone());
        unread.content = Some(false);
        let expand = |entry: SourceConfiguration| {
            let roots = if entry.path == home {
                vec![
                    home.clone(),
                    private.clone(),
                    private.join("docs"),
                    other.clone(),
                ]
            } else {
                vec![data.clone()]
            };
            roots
                .into_iter()
                .map(|path| SourceConfiguration {
                    path,
                    ..entry.clone()
                })
                .collect()
        };
        let sources = Sources::from_entries(
            vec![SourceConfiguration::new(home.clone()), unread],
            &Defaults::default(),
            expand,
        );
        for (folder, inside, read) in [
            (&home, "a.txt", true),
            (&private, "a.txt", false),
            (&private, "docs/a.txt", false),
            (&other, "a.txt", true),
        ] {
            let source = sources.owner(&folder.join(inside)).unwrap();
            assert_eq!((&source.path, source.content), (folder, read), "{inside}");
        }
    }

    #[test]
    fn links_on_foreign_disks_need_consent() {
        // Following links also resolves the source's own path, on any file system.
        let base = crate::test_env::scratch_dir("lsearch-foreign-links");
        let (disk, link) = (base.join("disk"), base.join("link"));
        std::fs::create_dir_all(&disk).unwrap();
        std::os::unix::fs::symlink(&disk, &link).unwrap();
        let disk = std::fs::canonicalize(&disk).unwrap();
        for (removable, network, asked, followed) in [
            (false, false, None, true),
            (true, false, None, false),
            (false, true, None, false),
            (true, false, Some(true), true),
        ] {
            let source = SourceConfiguration {
                path: link.clone(),
                name: None,
                content: None,
                metadata: None,
                follow_symlinks: asked,
                symlink_policy: None,
                removable,
                network,
            };
            let roots = expand_source_configuration(source, &Defaults::default(), true);
            assert_eq!(
                roots[0].path,
                if followed { &disk } else { &link }.as_path(),
                "removable {removable}, network {network}, asked {asked:?}"
            );
        }
    }
}
