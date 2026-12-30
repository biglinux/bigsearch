//! Tantivy's `MmapDirectory` without its `fsync` calls and without its polling.
//!
//! Both indexes are rebuilt from the sources, so a power cut costs at most the commits
//! that did not reach the disk: a torn index fails to open and
//! [`crate::index::open_or_create`] recreates it, and a stale one is repaired by
//! `recovery`. Three calls are left out: on each segment file, on the `meta.json`
//! temporary and on the directory.
//!
//! `meta.json` is watched with inotify; tantivy's own watcher reads and checksums it
//! every 500 ms, on a thread per index.
use notify::event::{EventKind, ModifyKind, RenameMode};
use notify::{Config, EventKindMask, RecommendedWatcher, RecursiveMode, Watcher};
use std::fs::TryLockError;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tantivy::Directory;
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    AntiCallToken, DirectoryLock, FileHandle, Lock, MmapDirectory, TerminatingWrite, WatchCallback,
    WatchCallbackList, WatchHandle, WritePtr,
};

/// Tantivy's `SafeFileWriter` without the `sync_data` on terminate.
struct UnsyncedFile(std::fs::File);

impl Write for UnsyncedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl TerminatingWrite for UnsyncedFile {
    fn terminate_ref(&mut self, _: AntiCallToken) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// Unlocks on drop. Closing the file is not enough: an extractor being started holds a
/// copy of the descriptor until its `exec`, and the next writer would find the index busy.
struct HeldLock(std::fs::File);

impl Drop for HeldLock {
    fn drop(&mut self) {
        if let Err(error) = self.0.unlock() {
            log::warn!("index lock not released: {error}");
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct NoFsyncDirectory {
    inner: MmapDirectory,
    root: PathBuf,
    /// Started by the first reader that follows commits; `None` when inotify is
    /// unavailable, and tantivy's polling takes over.
    meta_watch: Arc<OnceLock<Option<MetaWatch>>>,
}

impl NoFsyncDirectory {
    pub fn open(root: &Path) -> tantivy::Result<Self> {
        Ok(Self {
            inner: MmapDirectory::open(root)?,
            root: root.to_path_buf(),
            meta_watch: Arc::default(),
        })
    }

    /// For queries: maps every file `MADV_RANDOM`, or the kernel's read-ahead makes the
    /// first query on a cold cache read most of the index. The writer keeps read-ahead:
    /// merges read segments front to back.
    pub fn open_for_queries(root: &Path) -> tantivy::Result<Self> {
        Ok(Self {
            inner: MmapDirectory::open_with_madvice(root, tantivy::directory::Advice::Random)?,
            root: root.to_path_buf(),
            meta_watch: Arc::default(),
        })
    }
}

/// The readers to reload, and the watch that says when.
struct MetaWatch {
    callbacks: Arc<WatchCallbackList>,
    _watcher: notify::RecommendedWatcher,
}

impl std::fmt::Debug for MetaWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetaWatch")
    }
}

impl MetaWatch {
    fn start(root: &Path) -> Option<Self> {
        let callbacks = Arc::new(WatchCallbackList::default());
        let fired = callbacks.clone();
        // Only a rename publishes a commit. The writes of its segment files would wake
        // this thread tens of times before it, and IN_OPEN at every reload.
        let config = Config::default().with_event_kinds(EventKindMask::MODIFY_NAME);
        let mut watcher = RecommendedWatcher::new(
            move |event: notify::Result<notify::Event>| {
                // A commit may be among the events the watch lost.
                if event.map_or(true, |event| event.need_rescan() || is_meta_commit(&event)) {
                    // As tantivy's poller does: the reloads end before the next event.
                    let _ = fired.broadcast().wait();
                }
            },
            config,
        )
        .map_err(|e| log::warn!("index watch unavailable, polling instead: {e}"))
        .ok()?;
        watcher
            .watch(root, RecursiveMode::NonRecursive)
            .map_err(|e| log::warn!("index watch unavailable, polling instead: {e}"))
            .ok()?;
        Some(Self {
            callbacks,
            _watcher: watcher,
        })
    }
}

/// Whether `event` is the rename of a new `meta.json` into place, which publishes a
/// commit. Only the arrival counts: inotify reports the rename again as the `Both` pair.
fn is_meta_commit(event: &notify::Event) -> bool {
    matches!(
        event.kind,
        EventKind::Modify(ModifyKind::Name(RenameMode::To))
    ) && event
        .paths
        .iter()
        .any(|path| path.file_name() == Some(std::ffi::OsStr::new("meta.json")))
}

impl Directory for NoFsyncDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    /// Reimplemented because the sync is inside the writer `MmapDirectory` returns.
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(self.root.join(path))
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    OpenWriteError::FileAlreadyExists(path.to_path_buf())
                }
                _ => OpenWriteError::wrap_io_error(e, path.to_path_buf()),
            })?;
        Ok(std::io::BufWriter::new(Box::new(UnsyncedFile(file))))
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }

    /// The rename is atomic for a reader; after a power cut the new content may be
    /// missing. The pid alone makes the temporary's name unique: only the holder of the
    /// writer lock writes here.
    fn atomic_write(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        let target = self.root.join(path);
        let mut temp_name = target
            .file_name()
            .unwrap_or(std::ffi::OsStr::new("atomic"))
            .to_os_string();
        temp_name.push(format!(".tmp{}", std::process::id()));
        let temp = target.with_file_name(temp_name);

        let mut file = std::fs::File::create(&temp)?;
        if let Err(e) = file.write_all(data).and_then(|()| file.flush()) {
            drop(file);
            let _ = std::fs::remove_file(&temp);
            return Err(e);
        }
        drop(file);
        std::fs::rename(&temp, &target)
    }

    fn sync_directory(&self) -> std::io::Result<()> {
        Ok(())
    }

    /// The same `flock` as `MmapDirectory`, reimplemented for how [`HeldLock`] ends it.
    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root.join(&lock.filepath))
            .map_err(LockError::wrap_io_error)?;
        if lock.is_blocking {
            file.lock().map_err(LockError::wrap_io_error)?;
        } else {
            file.try_lock().map_err(|error| match error {
                TryLockError::WouldBlock => LockError::LockBusy,
                TryLockError::Error(error) => LockError::wrap_io_error(error),
            })?;
        }
        Ok(DirectoryLock::from(Box::new(HeldLock(file))))
    }

    fn watch(&self, watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        match self.meta_watch.get_or_init(|| MetaWatch::start(&self.root)) {
            Some(meta_watch) => {
                let handle = meta_watch.callbacks.subscribe(watch_callback);
                // A reader loads `meta.json` before it subscribes, and nobody announces
                // a commit made in between. Reloading once closes that gap.
                let _ = meta_watch.callbacks.broadcast().wait();
                Ok(handle)
            }
            None => self.inner.watch(watch_callback),
        }
    }
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use super::*;

    #[test]
    fn atomic_write_leaves_no_temp() {
        let dir = crate::test_env::scratch_dir("bs-nosync");
        let directory = NoFsyncDirectory::open(&dir).unwrap();

        directory
            .atomic_write(Path::new("meta.json"), b"first")
            .unwrap();
        assert_eq!(
            directory.atomic_read(Path::new("meta.json")).unwrap(),
            b"first"
        );

        directory
            .atomic_write(Path::new("meta.json"), b"second")
            .unwrap();
        assert_eq!(
            directory.atomic_read(Path::new("meta.json")).unwrap(),
            b"second"
        );

        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "temp files left behind: {leftovers:?}"
        );
    }

    /// The copy stands for the one a child process holds between `fork` and `exec`.
    #[test]
    fn copied_descriptor_frees_the_lock() {
        use std::os::fd::BorrowedFd;
        let dir = crate::test_env::scratch_dir("bs-nosync-lock");
        let directory = NoFsyncDirectory::open(&dir).unwrap();
        let writer = &*tantivy::directory::INDEX_WRITER_LOCK;
        let held = directory.acquire_lock(writer).unwrap();
        assert!(matches!(
            directory.acquire_lock(writer),
            Err(LockError::LockBusy)
        ));

        let lock_file = dir.join(&writer.filepath).canonicalize().unwrap();
        let fd = std::fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .find(|entry| std::fs::read_link(entry.path()).is_ok_and(|target| target == lock_file))
            .and_then(|entry| entry.file_name().to_str()?.parse().ok())
            .unwrap();
        // SAFETY: `held` keeps this descriptor open until the drop below.
        let copy = unsafe { BorrowedFd::borrow_raw(fd) }
            .try_clone_to_owned()
            .unwrap();
        drop(held);
        assert!(directory.acquire_lock(writer).is_ok());
        drop(copy);
    }

    /// A reload reads `meta.json`: a read counted as a commit would reload forever.
    #[test]
    fn only_commits_wake_the_watch() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = crate::test_env::scratch_dir("bs-nosync-watch");
        let directory = NoFsyncDirectory::open(&dir).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let _handle = directory
            .watch(WatchCallback::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            }))
            .unwrap();
        assert!(
            matches!(directory.meta_watch.get(), Some(Some(_))),
            "inotify watch did not start"
        );
        // Subscribing reloads once, for a commit made before it.
        assert_eq!(calls.load(Ordering::SeqCst), 1, "no reload on subscribe");

        directory
            .atomic_write(Path::new("meta.json"), b"commit")
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while calls.load(Ordering::SeqCst) == 1 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a commit must wake the watch exactly once"
        );

        for _ in 0..5 {
            directory.atomic_read(Path::new("meta.json")).unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(calls.load(Ordering::SeqCst), 2, "a read woke the watch");
    }

    /// The service's query readers live as long as it does.
    #[test]
    fn a_long_lived_reader_follows_commits() {
        let dir = crate::test_env::scratch_dir("bs-nosync-reload");
        let index = crate::index::open_or_create(&dir).unwrap();
        let f = crate::index::fields(&index).unwrap();
        let reader = index.reader().unwrap();
        let mut writer = crate::index::background_writer(&index).unwrap();
        crate::scan::add_name_only(&writer, &f, Path::new("/docs/recarregado.md"), None).unwrap();
        writer.commit().unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reader.searcher().num_docs() == 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(reader.searcher().num_docs(), 1);

        drop(writer);
    }

    /// The service writes through one instance and reads queries through another.
    #[test]
    fn query_instance_follows_the_writer() {
        let dir = crate::test_env::scratch_dir("bs-nosync-query");
        let index = crate::index::open_or_create(&dir).unwrap();
        let f = crate::index::fields(&index).unwrap();
        let mut writer = crate::index::background_writer(&index).unwrap();
        crate::scan::add_name_only(&writer, &f, Path::new("/docs/primeiro.md"), None).unwrap();
        writer.commit().unwrap();

        let reader = crate::index::open_for_queries(&dir)
            .unwrap()
            .reader()
            .unwrap();
        assert_eq!(reader.searcher().num_docs(), 1);
        crate::scan::add_name_only(&writer, &f, Path::new("/docs/segundo.md"), None).unwrap();
        writer.commit().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while reader.searcher().num_docs() < 2 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(reader.searcher().num_docs(), 2);

        // Each mapping's header names its file; its VmFlags line follows, with `rr` for
        // MADV_RANDOM.
        let smaps = std::fs::read_to_string("/proc/self/smaps").unwrap();
        let mut in_index = false;
        let mut random = 0;
        for line in smaps.lines() {
            if line
                .split_whitespace()
                .nth(1)
                .is_some_and(|f| f.contains('-'))
            {
                in_index = line.contains(dir.to_str().unwrap());
            } else if in_index && line.starts_with("VmFlags:") {
                random += usize::from(line.split_whitespace().any(|flag| flag == "rr"));
            }
        }
        assert!(
            random > 0,
            "no index file of the query instance is mapped MADV_RANDOM"
        );

        drop(writer);
    }

    #[test]
    fn commits_through_the_index_stay_searchable() {
        let dir = crate::test_env::scratch_dir("bs-nosync-idx");
        let index = crate::index::open_or_create(&dir).unwrap();
        let f = crate::index::fields(&index).unwrap();
        let mut writer = crate::index::background_writer(&index).unwrap();

        for n in 0..20 {
            crate::scan::add_name_only(&writer, &f, Path::new(&format!("/docs/nota-{n}.md")), None)
                .unwrap();
            writer.commit().unwrap();
        }
        drop(writer);

        assert_eq!(crate::index::document_count(&index.reader().unwrap()), 20);
        assert_eq!(
            crate::query::search(
                &index.reader().unwrap(),
                "nota-7",
                &big_indexd_client::Filter::default(),
                10
            )
            .unwrap()
            .len(),
            1
        );

        // `open_existing` opens every segment `meta.json` names.
        drop(index);
        let reopened = crate::index::open_or_create(&dir).unwrap();
        assert_eq!(
            crate::index::document_count(&reopened.reader().unwrap()),
            20
        );
    }
}
