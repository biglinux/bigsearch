//! Resolve the configured scan roots: expand top-level symlinks under a root
//! into real, disjoint local directories according to the symlink policy,
//! rejecting network/virtual mounts and operating-system trees.
use big_search_config::SymlinkPolicy;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MountKind {
    Local,
    Network,
    Virtual,
    Unknown,
}

/// Links followed while resolving a path by hand, as many as the kernel does.
const MAX_LINKS: usize = 40;

/// The real path of a source, under which its rows are stored. That of an
/// unplugged one, whose folder is gone, is what its links and the folders still
/// there make of it, so that its rows are known to be offline.
pub(crate) fn resolved(path: &Path) -> PathBuf {
    let (mut head, mut gone) = (path.to_path_buf(), PathBuf::new());
    let mut links = 0;
    loop {
        if let Ok(real) = std::fs::canonicalize(&head) {
            return if gone.as_os_str().is_empty() {
                real
            } else {
                real.join(gone)
            };
        }
        let Some(parent) = head.parent() else {
            return path.to_path_buf();
        };
        if let Ok(target) = std::fs::read_link(&head)
            && links < MAX_LINKS
        {
            links += 1;
            head = parent.join(target);
            continue;
        }
        let Some(name) = head.file_name() else {
            return path.to_path_buf();
        };
        gone = if gone.as_os_str().is_empty() {
            PathBuf::from(name)
        } else {
            Path::new(name).join(gone)
        };
        head = parent.to_path_buf();
    }
}

/// Expand a base root set for symlink-aware scanning. The walk itself never
/// follows symlinks, so deep links and loops are left alone. Only top-level links
/// under a configured root are evaluated, and the target policy decides which
/// local personal directories are added as real scan roots.
pub(crate) fn resolve_roots_with_policy(
    base: &[PathBuf],
    follow: bool,
    policy: SymlinkPolicy,
) -> Vec<PathBuf> {
    resolve_roots_with_mount_classifier(base, follow, policy, mount_kind_for_path)
}

fn resolve_roots_with_mount_classifier(
    base: &[PathBuf],
    follow: bool,
    policy: SymlinkPolicy,
    mount_kind_for: impl Fn(&Path) -> MountKind,
) -> Vec<PathBuf> {
    if !follow {
        return base.to_vec();
    }
    let mut targets: Vec<PathBuf> = Vec::new();
    for root in base {
        targets.push(resolved(root));
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let is_symlink = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_symlink());
            if !is_symlink {
                continue;
            }
            // canonicalize resolves the link (and any chain) to a real path. The
            // walk still uses follow_links(false), so only these top-level
            // user-visible links are evaluated.
            if let Ok(target) = std::fs::canonicalize(&path)
                && !(policy == SymlinkPolicy::PersonalLocal
                    && (is_hidden_path(&path) || leads_to_hidden(&target, root)))
            {
                targets.extend(accepted_symlink_targets(&target, policy, &mount_kind_for));
            }
        }
    }
    prune_nested(targets)
}

/// Whether a hidden folder is on the way to `target`, past what it shares with
/// the source `root` that links to it: hidden files stay out of the index, by
/// whatever name they are reached.
fn leads_to_hidden(target: &Path, root: &Path) -> bool {
    let shared = target
        .components()
        .zip(resolved(root).components())
        .take_while(|(a, b)| a == b)
        .count();
    target
        .components()
        .skip(shared)
        .any(|part| crate::scan::is_hidden(part.as_os_str()))
}

fn accepted_symlink_targets(
    target: &Path,
    policy: SymlinkPolicy,
    mount_kind_for: &impl Fn(&Path) -> MountKind,
) -> Vec<PathBuf> {
    if !target.is_dir() || mount_kind_for(target) != MountKind::Local {
        return Vec::new();
    }
    match policy {
        SymlinkPolicy::LocalExact => vec![target.to_path_buf()],
        SymlinkPolicy::PersonalLocal => personal_local_targets(target),
    }
}

fn personal_local_targets(target: &Path) -> Vec<PathBuf> {
    if is_rejected_system_target(target) {
        return Vec::new();
    }
    if !looks_like_operating_system_root(target) {
        return vec![target.to_path_buf()];
    }
    let mut derived = windows_personal_targets(target);
    derived.extend(linux_home_targets(target));
    // Whoever wrote the disk chose its links: one on the way would bring in a
    // folder that none of these checks saw.
    derived.retain(|dir| std::fs::canonicalize(dir).is_ok_and(|real| real == *dir));
    derived
}

fn windows_personal_targets(target: &Path) -> Vec<PathBuf> {
    let users = target.join("Users");
    if !users.is_dir() {
        return Vec::new();
    }
    let mut roots = Vec::new();
    let Ok(entries) = std::fs::read_dir(users) else {
        return roots;
    };
    for entry in entries.flatten() {
        let user_dir = entry.path();
        if !user_dir.is_dir() || is_windows_system_user_dir(&user_dir) {
            continue;
        }
        for name in [
            "Desktop",
            "Documents",
            "Downloads",
            "Pictures",
            "Music",
            "Videos",
            "OneDrive",
        ] {
            let personal_dir = user_dir.join(name);
            if personal_dir.is_dir() {
                roots.push(personal_dir);
            }
        }
    }
    roots
}

fn linux_home_targets(target: &Path) -> Vec<PathBuf> {
    let home = target.join("home");
    if !home.is_dir() {
        return Vec::new();
    }
    let mut roots = Vec::new();
    let Ok(entries) = std::fs::read_dir(home) else {
        return roots;
    };
    for entry in entries.flatten() {
        let user_dir = entry.path();
        if user_dir.is_dir() && !is_hidden_path(&user_dir) {
            roots.push(user_dir);
        }
    }
    roots
}

fn is_windows_system_user_dir(path: &Path) -> bool {
    let Some(name) = lowercase_file_name(path) else {
        return true;
    };
    matches!(
        name.as_str(),
        "all users" | "default" | "default user" | "public"
    )
}

fn is_rejected_system_target(path: &Path) -> bool {
    let components = lowercase_components(path);
    if components
        .windows(3)
        .any(|parts| parts[0] == "users" && parts[2] == "appdata")
    {
        return true;
    }
    lowercase_file_name(path).is_some_and(|name| {
        matches!(
            name.as_str(),
            "windows"
                | "program files"
                | "program files (x86)"
                | "programdata"
                | "$recycle.bin"
                | "system volume information"
                | "recovery"
                | "efi"
                | "usr"
                | "etc"
                | "var"
                | "opt"
                | "boot"
                | "root"
                | "proc"
                | "sys"
                | "dev"
                | "run"
        )
    })
}

fn looks_like_operating_system_root(path: &Path) -> bool {
    (path.join("Windows").is_dir() && path.join("Program Files").is_dir())
        || (path.join("etc").is_dir() && path.join("usr").is_dir() && path.join("var").is_dir())
}

fn lowercase_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

fn lowercase_file_name(path: &Path) -> Option<String> {
    path.file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
}

fn is_hidden_path(path: &Path) -> bool {
    path.file_name().is_some_and(crate::scan::is_hidden)
}

fn mount_kind_for_path(path: &Path) -> MountKind {
    crate::mounts::mount_for(path)
        .map_or(MountKind::Unknown, |mount| classify_fstype(&mount.fstype))
}

pub(crate) fn classify_fstype(fstype: &str) -> MountKind {
    match fstype {
        "ext2" | "ext3" | "ext4" | "btrfs" | "xfs" | "f2fs" | "bcachefs" | "zfs" | "ntfs"
        | "ntfs3" | "exfat" | "vfat" | "fuseblk" | "hfsplus" | "apfs" => MountKind::Local,
        "nfs" | "nfs4" | "cifs" | "smb3" | "sshfs" | "fuse.sshfs" | "davfs" | "ceph" | "9p"
        | "fuse.rclone" | "fuse.gvfsd-fuse" => MountKind::Network,
        "proc" | "sysfs" | "devtmpfs" | "devpts" | "tmpfs" | "securityfs" | "cgroup"
        | "cgroup2" | "pstore" | "efivarfs" | "debugfs" | "tracefs" | "configfs" | "overlay"
        | "squashfs" | "autofs" | "mqueue" | "hugetlbfs" | "fuse.portal" => MountKind::Virtual,
        _ => MountKind::Unknown,
    }
}

/// Sort canonical paths and drop any that is equal to, or nested under, an
/// earlier (shorter) one, leaving a disjoint set so the walk scans each subtree
/// exactly once.
fn prune_nested(mut roots: Vec<PathBuf>) -> Vec<PathBuf> {
    roots.sort();
    roots.dedup();
    let mut kept: Vec<PathBuf> = Vec::new();
    for root in roots {
        // Sorting puts every ancestor before its descendants, so a root nested
        // under any already-kept root is dropped (component-wise `starts_with`).
        if kept.iter().any(|prev| root.starts_with(prev)) {
            continue;
        }
        kept.push(root);
    }
    kept
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use super::*;

    #[test]
    fn resolve_roots_expands_and_prunes() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-roots");
        let home = base.join("home");
        let ext = base.join("ext"); // a real external tree, linked from home
        std::fs::create_dir_all(home.join("realdir")).unwrap();
        std::fs::create_dir_all(ext.join("sub")).unwrap();
        symlink(&ext, home.join("extlink")).unwrap(); // top-level link -> ext
        symlink(ext.join("sub"), home.join("sublink")).unwrap(); // -> ext/sub (nested)

        let canon_home = std::fs::canonicalize(&home).unwrap();
        let canon_ext = std::fs::canonicalize(&ext).unwrap();

        // follow OFF: base returned unchanged.
        assert_eq!(
            resolve_roots_with_policy(
                std::slice::from_ref(&home),
                false,
                SymlinkPolicy::PersonalLocal
            ),
            vec![home.clone()]
        );

        // local-exact: home + ext; ext/sub dropped (nested under ext).
        let on = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::LocalExact,
            |_| MountKind::Local,
        );
        assert!(on.contains(&canon_home), "home kept: {on:?}");
        assert!(on.contains(&canon_ext), "ext target added: {on:?}");
        assert!(
            !on.contains(&canon_ext.join("sub")),
            "nested pruned: {on:?}"
        );
        assert_eq!(on.len(), 2, "exactly home + ext: {on:?}");
    }

    #[test]
    fn personal_policy_rejects_hidden_targets() {
        let base = crate::test_env::scratch_dir("lsearch-hiddenlink");
        let disk = base.join("disk");
        std::fs::create_dir_all(&disk).unwrap();
        for (link, target) in [
            ("a", "home/.ssh"),
            ("b", "home/.cfg/x"),
            (".cache", "home/cache"),
            ("c", "home/docs"),
        ] {
            std::fs::create_dir_all(base.join(target)).unwrap();
            std::os::unix::fs::symlink(base.join(target), disk.join(link)).unwrap();
        }
        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&disk),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        let base = std::fs::canonicalize(&base).unwrap();
        assert_eq!(roots, [base.join("disk"), base.join("home/docs")]);
    }

    #[test]
    fn symlink_policy_takes_windows_user_dirs() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-winlink");
        let home = base.join("home");
        let windows = base.join("WindowsDisk");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(windows.join("Windows")).unwrap();
        std::fs::create_dir_all(windows.join("Program Files")).unwrap();
        std::fs::create_dir_all(windows.join("Users/Bruno/Documents")).unwrap();
        std::fs::create_dir_all(windows.join("Users/Bruno/Downloads")).unwrap();
        std::fs::create_dir_all(windows.join("Users/Bruno/AppData")).unwrap();
        std::fs::create_dir_all(windows.join("Users/Public/Documents")).unwrap();
        symlink(&windows, home.join("windows")).unwrap();
        symlink(windows.join("Users/Bruno/AppData"), home.join("programs")).unwrap();

        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        let docs = std::fs::canonicalize(windows.join("Users/Bruno/Documents")).unwrap();
        let downloads = std::fs::canonicalize(windows.join("Users/Bruno/Downloads")).unwrap();
        let appdata = std::fs::canonicalize(windows.join("Users/Bruno/AppData")).unwrap();
        let public_docs = std::fs::canonicalize(windows.join("Users/Public/Documents")).unwrap();
        let win_root = std::fs::canonicalize(&windows).unwrap();

        assert!(roots.contains(&docs), "documents accepted: {roots:?}");
        assert!(roots.contains(&downloads), "downloads accepted: {roots:?}");
        assert!(!roots.contains(&appdata), "appdata rejected: {roots:?}");
        assert!(
            !roots.contains(&public_docs),
            "public user rejected: {roots:?}"
        );
        assert!(
            !roots.contains(&win_root),
            "windows root rejected: {roots:?}"
        );
    }

    /// A link to a system's folder, or to a disk that holds a system and no
    /// personal folder, adds nothing.
    #[test]
    fn linked_system_folders_left_out() {
        let base = crate::test_env::scratch_dir("lsearch-syslink");
        let base = std::fs::canonicalize(&base).unwrap();
        let home = base.join("home");
        std::fs::create_dir(&home).unwrap();
        let link = |name: &str, target: &str, holds: &[&str]| {
            let target = base.join(target);
            std::fs::create_dir_all(&target).unwrap();
            for folder in holds {
                std::fs::create_dir_all(target.join(folder)).unwrap();
            }
            std::os::unix::fs::symlink(&target, home.join(name)).unwrap();
        };
        for (n, system) in [
            "Windows",
            "Program Files",
            "Program Files (x86)",
            "ProgramData",
            "$Recycle.Bin",
            "System Volume Information",
            "Recovery",
            "EFI",
            "usr",
            "etc",
            "var",
            "opt",
            "boot",
            "root",
        ]
        .iter()
        .enumerate()
        {
            link(&format!("system{n}"), &format!("disk/{system}"), &["x"]);
        }
        link("windows", "c", &["Windows", "Program Files"]);
        link("linux", "old", &["etc", "usr", "var"]);
        link("photos", "disk/photos", &["x"]);
        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        assert_eq!(roots, [base.join("disk/photos"), home]);
    }

    /// Guards: security refusal: a linked disk names no folder outside itself.
    #[test]
    fn linked_disk_cannot_redirect() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-redirect");
        let base = std::fs::canonicalize(&base).unwrap();
        let home = base.join("home");
        let disk = base.join("disk");
        for dir in [
            "home/.ssh/keys",
            "home/.cfg",
            "disk/etc",
            "disk/usr",
            "disk/var",
            "disk/home/ana",
            "disk/Users/Ana",
        ] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
        }
        symlink(home.join(".ssh"), disk.join("home/x")).unwrap();
        symlink(home.join(".cfg"), disk.join("Users/Ana/Documents")).unwrap();
        // The folder of the homes is a link itself.
        let other = base.join("other");
        std::fs::create_dir_all(&other).unwrap();
        symlink(home.join(".ssh"), other.join("home")).unwrap();
        symlink(&disk, home.join("disk")).unwrap();
        symlink(&other, home.join("other")).unwrap();

        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        assert_eq!(roots, [disk.join("home/ana"), home, other]);
    }

    #[test]
    fn symlink_policy_takes_linux_home_dirs() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-linuxlink");
        let home = base.join("home");
        let old_root = base.join("OldLinux");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(old_root.join("etc")).unwrap();
        std::fs::create_dir_all(old_root.join("usr")).unwrap();
        std::fs::create_dir_all(old_root.join("var")).unwrap();
        std::fs::create_dir_all(old_root.join("home/bruno/Documents")).unwrap();
        symlink(&old_root, home.join("old-linux")).unwrap();

        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        let user_home = std::fs::canonicalize(old_root.join("home/bruno")).unwrap();
        let old_root = std::fs::canonicalize(&old_root).unwrap();

        assert!(
            roots.contains(&user_home),
            "linux user home accepted: {roots:?}"
        );
        assert!(!roots.contains(&old_root), "linux root rejected: {roots:?}");
    }

    #[test]
    fn personal_symlink_policy_rejects_network_targets() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-netlink");
        let home = base.join("home");
        let network = base.join("nas");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(network.join("Documents")).unwrap();
        symlink(&network, home.join("nas")).unwrap();

        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |path| {
                if path.starts_with(&network) {
                    MountKind::Network
                } else {
                    MountKind::Local
                }
            },
        );
        let network = std::fs::canonicalize(&network).unwrap();

        assert!(
            !roots.contains(&network),
            "network link rejected: {roots:?}"
        );
    }

    #[test]
    fn symlink_policy_accepts_local_data_dir() {
        use std::os::unix::fs::symlink;

        let base = crate::test_env::scratch_dir("lsearch-datalink");
        let home = base.join("home");
        let local_photos_target = base.join("DataDisk/Photos");
        std::fs::create_dir_all(&home).unwrap();
        // Folders named as a system's are, on a disk that holds no system.
        std::fs::create_dir_all(local_photos_target.join("home/reforma")).unwrap();
        std::fs::create_dir_all(local_photos_target.join("Users/Ana/Documents")).unwrap();
        symlink(&local_photos_target, home.join("photos")).unwrap();

        let roots = resolve_roots_with_mount_classifier(
            std::slice::from_ref(&home),
            true,
            SymlinkPolicy::PersonalLocal,
            |_| MountKind::Local,
        );
        let canonical_local_photos_target = std::fs::canonicalize(&local_photos_target).unwrap();

        let home = std::fs::canonicalize(&home).unwrap();
        assert_eq!(roots, [canonical_local_photos_target, home]);
    }

    #[test]
    fn network_and_virtual_mounts_are_rejected() {
        assert_eq!(classify_fstype("ext4"), MountKind::Local);
        assert_eq!(classify_fstype("ntfs3"), MountKind::Local);
        assert_eq!(classify_fstype("cifs"), MountKind::Network);
        assert_eq!(classify_fstype("nfs4"), MountKind::Network);
        assert_eq!(classify_fstype("proc"), MountKind::Virtual);
        assert_eq!(classify_fstype("madeupfs"), MountKind::Unknown);
    }
}
