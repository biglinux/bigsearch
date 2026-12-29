//! The folders to index and what each one asks for. A source may be a removable
//! or network mount; each carries its file system's identity, so that a hit on
//! one that is unplugged is still found and says which device it is on.
use crate::{paths, settings};
use big_search_config::{Defaults, SourceEntry as SourceConfiguration};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// A resolved indexing source: a directory, its extraction policy, and the
/// device identity that recognizes it across (un)mounts.
#[derive(Debug, Clone)]
pub struct Source {
    pub path: PathBuf,
    /// Stable id: the filesystem UUID when known, else the canonical path.
    pub id: String,
    /// Display / device name (config `name` › fs label › path basename).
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

    /// Whether its directory exists and is non-empty. An unplugged disk or an
    /// unmounted share reads as empty or gone: its catalogue is kept, not
    /// scanned again.
    pub(crate) fn is_available(&self) -> bool {
        std::fs::read_dir(&self.path).is_ok_and(|mut entries| entries.next().is_some())
    }

    /// Whether it may change where this machine does not see it: marked
    /// removable or network, or on such a mount, or holding one where the walk
    /// goes.
    pub fn is_detachable(&self, scope: &crate::scan::Scope) -> bool {
        self.retained_when_unavailable() || crate::mounts::detachable(&self.path, scope)
    }
}

/// The resolved source set, most-specific (longest path) first.
pub struct Sources {
    list: Vec<Source>,
}

impl Sources {
    /// Load config; fall back to the home root (symlink-expanded when enabled)
    /// if no sources are configured.
    pub fn load() -> Self {
        let config_file = settings::read_config();
        let default_follow = settings::follow_symlinks(&config_file.defaults);
        let raw = if config_file.sources.is_empty() {
            default_sources()
        } else {
            config_file.sources.clone()
        };

        let mut list: Vec<Source> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for source in raw
            .into_iter()
            .flat_map(|s| expand_source_configuration(s, &config_file.defaults, default_follow))
            .map(|s| resolve(s, &config_file.defaults))
        {
            if seen.insert(source.path.clone()) {
                list.push(source);
            }
        }
        list.sort_by_key(|s| std::cmp::Reverse(s.path.as_os_str().len()));
        Self { list }
    }

    pub fn all(&self) -> &[Source] {
        &self.list
    }

    /// The source owning `path` (longest matching prefix). A path with a `..`
    /// component has none: `starts_with` compares components without resolving
    /// them, so `<source>/..` would pass for the folder above the source.
    pub(crate) fn owner(&self, path: &Path) -> Option<&Source> {
        if path.components().any(|part| part == Component::ParentDir) {
            return None;
        }
        self.list.iter().find(|s| path.starts_with(&s.path))
    }

    /// The catalogue key of a path a client asks the daemon to read: its
    /// [`normalized_client_path`] with the longest existing ancestor resolved,
    /// so a symlink inside a source is keyed where it leads. `None` when that
    /// lands outside every source as resolved at load (a source folder since
    /// replaced by a symlink leads nowhere new), or a lookup fails other than
    /// by a missing component.
    pub fn resolved_client_path(&self, path: &Path) -> Option<PathBuf> {
        let spelled = normalized_client_path(path)?;
        let mut existing = spelled.as_path();
        let resolved = loop {
            match std::fs::canonicalize(existing) {
                Ok(resolved) => break resolved,
                // Missing (a component gone, or a file where a folder was),
                // and no dangling symlink that could lead out once its target
                // appears.
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) && std::fs::symlink_metadata(existing).is_err() =>
                {
                    existing = existing.parent()?;
                }
                Err(_) => return None,
            }
        };
        let tail = spelled.strip_prefix(existing).ok()?;
        // `join` of an empty tail would add a trailing `/` to the key.
        let key = if tail.as_os_str().is_empty() {
            resolved
        } else {
            resolved.join(tail)
        };
        self.list
            .iter()
            .any(|source| key.starts_with(&source.path))
            .then_some(key)
    }

    /// The key rows about a client path are kept under: its
    /// [`Self::resolved_client_path`] when inside a source, so every spelling
    /// of one file finds the same rows; otherwise as spelled, for a file
    /// anywhere or one whose source is gone. `None` when relative or holding
    /// `..`.
    pub(crate) fn client_row_key(&self, path: &Path) -> Option<PathBuf> {
        self.resolved_client_path(path)
            .or_else(|| normalized_client_path(path))
    }
}

/// Process-wide resolved sources (loaded once: config + device probe).
pub fn configured() -> &'static Sources {
    static SOURCES: OnceLock<Sources> = OnceLock::new();
    SOURCES.get_or_init(Sources::load)
}

/// The configured sources available now, longest path first, as loaded.
pub fn available() -> Vec<&'static Source> {
    configured()
        .all()
        .iter()
        .filter(|source| source.is_available())
        .collect()
}

/// Extraction policy `(content, metadata)` for the source owning `path`; both
/// default to on for a path under no configured source.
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

/// Display name of the source owning `path` (empty if none). Stored on the doc
/// so a hit can report which device it lives on, even while offline.
pub(crate) fn name_of(path: &Path) -> String {
    configured()
        .owner(path)
        .map(|s| s.name.clone())
        .unwrap_or_default()
}

/// `path` spelled the way the catalogue keys paths: `.`, repeated and trailing
/// `/` dropped. `None` when relative or holding `..`, which a key never does.
pub fn normalized_client_path(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return None;
    }
    Some(path.components().collect())
}

/// Default source set when config lists none: the home root, symlink-expanded
/// into extra real-path roots when `follow` is on.
fn default_sources() -> Vec<SourceConfiguration> {
    vec![SourceConfiguration::new(paths::home_dir())]
}

fn expand_source_configuration(
    source_configuration: SourceConfiguration,
    defaults: &Defaults,
    default_follow: bool,
) -> Vec<SourceConfiguration> {
    // What a removable disk or a server links to is the choice of whoever wrote
    // it: followed only when its own source says so.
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

/// Filesystem UUID + label for the mount backing `path`. `None` for either
/// when unknown.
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
        // load() sorts most-specific first; mirror that here.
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
        // policy follows the owning source.
        assert_eq!(
            sources
                .owner(Path::new("/home/u/code/x.rs"))
                .map(|source| source.content),
            Some(false)
        );
    }

    /// Guards: security refusal: the reindex, origin and versions requests
    /// trust this answer to keep a client's path inside the searched folders.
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

    /// A source `src` holding `docs/a.txt`, beside a folder `outside` holding
    /// `secret.txt` and `sub/`: the scratch folder, its canonical path, and the
    /// sources.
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

    /// Guards: security refusal: a path a client names for the daemon to read
    /// stays inside a source after every symlink on the way is followed, and
    /// is keyed one way however it was spelled.
    #[test]
    fn client_paths_resolved_inside_sources() {
        let (_scratch, base, sources) = client_path_fixture("bs-client-path");
        let source = base.join("src");
        let outside = base.join("outside");
        std::os::unix::fs::symlink(&outside, source.join("out")).unwrap();
        std::os::unix::fs::symlink(source.join("docs"), source.join("inner")).unwrap();
        std::os::unix::fs::symlink(&source, base.join("via")).unwrap();
        std::os::unix::fs::symlink(outside.join("later"), source.join("dangling")).unwrap();
        // A folder removed and a file of its name written in its place.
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
        // Keys are text: compared as such, since `Path` equality ignores a
        // trailing `/`.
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

    /// Guards: security refusal: a source folder replaced by a symlink while
    /// the daemon runs leads the daemon nowhere new; the source stays the
    /// folder resolved at load.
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
        // Rows keep their spelling, so a file once there is still found.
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

    /// Guards: privacy: a link on a disk others write to must not add a folder of
    /// this computer unless that disk's own source asks for it.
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
