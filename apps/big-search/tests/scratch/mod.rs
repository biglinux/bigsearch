//! Scratch directories for the tests.
#![allow(
    dead_code,
    reason = "every test binary compiles this module; each uses part of it"
)]

use std::path::{Path, PathBuf};

/// An empty directory, private to the test and removed when dropped. It is in
/// `/tmp`, since the scan leaves out hidden folders and build folders, and
/// `TMPDIR` can lie in either.
pub struct ScratchDir(PathBuf);

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        // The test may have removed it, and a daemon may still write there.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn scratch_dir(name: &str) -> ScratchDir {
    scratch_dir_in(Path::new("/tmp"), name)
}

/// [`scratch_dir`] in `parent`, for programs to run, which `/tmp` may refuse.
pub fn scratch_dir_in(parent: &Path, name: &str) -> ScratchDir {
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let dir = parent.join(format!(
        "{name}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // Created here and only here: a path planted by someone else fails the test.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .expect("create a fresh scratch directory");
    ScratchDir(dir)
}

/// Root reads a folder of any mode, so a test of a refused permission shows nothing.
pub fn runs_as_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|process| process.uid() == 0)
}
