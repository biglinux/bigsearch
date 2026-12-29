//! Scratch directories for the tests.
#![allow(
    dead_code,
    reason = "every test binary compiles this module; each uses part of it"
)]

use std::path::Path;
use tempfile::TempDir;

/// An empty directory, private to the test and removed when dropped. It is in
/// `/tmp`, since the scan leaves out hidden folders and build folders, and
/// `TMPDIR` can lie in either.
pub struct ScratchDir(TempDir);

impl std::ops::Deref for ScratchDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        self.0.path()
    }
}

impl AsRef<Path> for ScratchDir {
    fn as_ref(&self) -> &Path {
        self.0.path()
    }
}

pub fn scratch_dir(name: &str) -> ScratchDir {
    scratch_dir_in(Path::new("/tmp"), name)
}

/// [`scratch_dir`] in `parent`, for programs to run, which `/tmp` may refuse.
pub fn scratch_dir_in(parent: &Path, name: &str) -> ScratchDir {
    let dir = tempfile::Builder::new()
        .prefix(&format!("{name}-"))
        .tempdir_in(parent);
    ScratchDir(dir.expect("create a fresh scratch directory"))
}

/// Root reads a folder of any mode, so a test of a refused permission shows nothing.
pub fn runs_as_root() -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").is_ok_and(|process| process.uid() == 0)
}
