//! Lightweight file origin/provenance store. Search remains owned by Tantivy;
//! this SQLite sidecar is consulted only for explicit origin requests or when a
//! query asks for origin summaries.
use crate::epoch::now_secs;
use crate::sqlite;
use anyhow::{Context, Result};
use big_indexd_client::{Hit, OriginProvenance, OriginSummary};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params, params_from_iter,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

mod departures;
mod downloads;
#[cfg(test)]
mod tests;

pub(crate) use departures::{Departure, Departures};
pub(crate) use downloads::domain_from_url;
use downloads::{read_xdg_origin_domain, should_probe_xdg_origin};

/// The format this build writes; the store holds it as `schema_version`. A
/// format older builds cannot write takes the next number.
const SCHEMA_VERSION: u32 = 2;
const ORIGIN_CAPABILITY: &str = "file_origin";
const ORIGIN_REGISTER_CAPABILITY: &str = "file_origin_register";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginKind {
    WebDownload,
    RemovableCopy,
    NetworkCopy,
    LocalCopy,
    AppCreated,
    DerivedFile,
    MovedOrRenamed,
    Unknown,
}

impl OriginKind {
    fn as_str(self) -> &'static str {
        match self {
            OriginKind::WebDownload => "web_download",
            OriginKind::RemovableCopy => "removable_copy",
            OriginKind::NetworkCopy => "network_copy",
            OriginKind::LocalCopy => "local_copy",
            OriginKind::AppCreated => "app_created",
            OriginKind::DerivedFile => "derived_file",
            OriginKind::MovedOrRenamed => "moved_or_renamed",
            OriginKind::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginConfidence {
    Low = 1,
    Medium = 2,
    High = 3,
}

#[derive(Clone, Debug)]
struct OriginRecord {
    path: String,
    /// The file's identity, as [`crate::history::identity`] gives it.
    fs: Option<i64>,
    ino: Option<i64>,
    born: Option<i64>,
    kind: OriginKind,
    confidence: OriginConfidence,
    source_app: Option<String>,
    source_path: Option<String>,
    source_device_id: Option<String>,
    source_device_label: Option<String>,
    source_domain: Option<String>,
    first_seen_at: i64,
    updated_at: i64,
}

impl OriginRecord {
    /// A file at `path`, seen arriving at `at`, with nothing known yet of
    /// where it came from.
    fn arrived(path: &Path, kind: OriginKind, confidence: OriginConfidence, at: i64) -> Self {
        let (fs, ino, born) = identity_of(path).map_or((None, None, None), |(fs, ino, born)| {
            (Some(fs), Some(ino), born)
        });
        Self {
            path: path_key(path),
            fs,
            ino,
            born,
            kind,
            confidence,
            source_app: None,
            source_path: None,
            source_device_id: None,
            source_device_label: None,
            source_domain: None,
            first_seen_at: at,
            updated_at: at,
        }
    }

    /// The sentence the command line prints, built when the record is read so
    /// that nothing in one language is stored. The desktop builds its own,
    /// translated, from `kind` and the fields.
    fn label(&self) -> String {
        let device = self.source_device_label.as_deref();
        match self.kind {
            OriginKind::WebDownload => match &self.source_domain {
                Some(domain) => format!("Downloaded from {domain}"),
                None => "Downloaded from the internet".to_owned(),
            },
            OriginKind::RemovableCopy => match device {
                Some(name) => format!("Copied from the removable drive {name}"),
                None => "Copied from a removable drive".to_owned(),
            },
            OriginKind::NetworkCopy => match device {
                Some(name) => format!("Copied from the network share {name}"),
                None => "Copied from a network share".to_owned(),
            },
            OriginKind::LocalCopy => "Copied on this computer".to_owned(),
            OriginKind::AppCreated => {
                format!("Created by {}", app_label(self.source_app.as_deref()))
            }
            OriginKind::DerivedFile => {
                let source = self.source_path.as_deref().unwrap_or_default();
                let name = Path::new(source)
                    .file_name()
                    .map_or_else(|| source.to_owned(), |n| n.to_string_lossy().into_owned());
                format!("Made from {name}")
            }
            OriginKind::MovedOrRenamed => "Moved or renamed on this computer".to_owned(),
            OriginKind::Unknown => "Origin unknown".to_owned(),
        }
    }

    fn into_provenance(self) -> OriginProvenance {
        OriginProvenance {
            kind: self.kind.as_str().to_string(),
            confidence: self.confidence as u8,
            label: self.label(),
            first_seen_at: self.first_seen_at,
            source_app: self.source_app,
            source_path: self.source_path,
            source_device_id: self.source_device_id,
            source_device_label: self.source_device_label,
            source_domain: self.source_domain,
        }
    }
}

#[derive(Debug)]
pub struct OriginSettings {
    pub enabled: bool,
    pub xattr_enabled: bool,
    pub watch_enabled: bool,
    pub query_enabled: bool,
    /// Read browsers' download lists to learn which site a file came from.
    /// Opt-in: that list belongs to the browser.
    pub browser_history: bool,
    pub max_batch: usize,
}

impl OriginSettings {
    /// The configuration file decides; the environment only overrides it.
    ///
    /// The desktop's switch for "remember where files came from" writes the
    /// file, so a value pinned in the service unit would leave that switch wired
    /// to nothing. The variables are for a developer running the service by hand.
    fn load() -> Self {
        let configured = big_search_config::read().origin;
        Self {
            enabled: env_bool("BIG_SEARCH_ORIGIN", configured.enabled),
            xattr_enabled: env_bool("BIG_SEARCH_ORIGIN_XATTR", true),
            watch_enabled: env_bool("BIG_SEARCH_ORIGIN_WATCH", configured.enabled),
            query_enabled: env_bool("BIG_SEARCH_ORIGIN_QUERY", true),
            browser_history: env_bool(
                "BIG_SEARCH_ORIGIN_BROWSER_HISTORY",
                configured.browser_history,
            ),
            max_batch: std::env::var("BIG_SEARCH_ORIGIN_MAX_BATCH")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256),
        }
    }
}

pub fn settings() -> &'static OriginSettings {
    static SETTINGS: OnceLock<OriginSettings> = OnceLock::new();
    SETTINGS.get_or_init(OriginSettings::load)
}

pub fn capabilities() -> Vec<String> {
    if settings().enabled {
        vec![
            ORIGIN_CAPABILITY.to_string(),
            ORIGIN_REGISTER_CAPABILITY.to_string(),
        ]
    } else {
        Vec::new()
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    crate::settings::env_bool(name).unwrap_or(default)
}

pub struct OriginWriter {
    conn: Option<Connection>,
}

impl OriginWriter {
    /// The writer for the origin database at `path`; one that records nothing
    /// when file origin is turned off.
    ///
    /// # Errors
    ///
    /// Returns an error when the origin database cannot be opened or its schema
    /// created, or a newer version of this program wrote it.
    pub fn open(path: PathBuf) -> Result<Self> {
        if !settings().enabled {
            return Ok(Self { conn: None });
        }
        Ok(Self {
            conn: Some(open_writer(&path)?),
        })
    }

    pub fn disabled() -> Self {
        Self { conn: None }
    }

    /// Records that the program `app_id` created `path`.
    ///
    /// # Errors
    ///
    /// Returns an error when `path` is relative, holds `..` or leads outside the configured
    /// sources, or the database cannot be written.
    pub fn register_created(&self, path: &Path, app_id: Option<&str>) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let path = key_under_source(path)?;
        let record = OriginRecord {
            source_app: app_id.map(str::to_string),
            ..OriginRecord::arrived(
                &path,
                OriginKind::AppCreated,
                OriginConfidence::High,
                now_secs(),
            )
        };
        upsert_record(conn, &record)
    }

    /// Records that `dst` is a copy of `src`.
    ///
    /// # Errors
    ///
    /// Returns an error when `dst` is relative, holds `..` or leads outside the configured
    /// sources, `src` is relative or holds `..`, or the database cannot be written.
    pub fn register_copy(&self, src: &Path, dst: &Path, app_id: Option<&str>) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let dst = key_under_source(dst)?;
        let src = spelled_source(src)?;
        let source = crate::settings::sources().owner(&src);
        let (kind, source_device_id, source_device_label) = match source {
            Some(source) if source.removable => (
                OriginKind::RemovableCopy,
                Some(source.id.clone()),
                Some(source.name.clone()),
            ),
            Some(source) if source.network => (
                OriginKind::NetworkCopy,
                Some(source.id.clone()),
                Some(source.name.clone()),
            ),
            _ => (OriginKind::LocalCopy, None, None),
        };
        let record = OriginRecord {
            source_app: app_id.map(str::to_string),
            source_path: Some(path_key(&src)),
            source_device_id,
            source_device_label,
            ..OriginRecord::arrived(&dst, kind, OriginConfidence::High, now_secs())
        };
        upsert_record(conn, &record)
    }

    /// Records that `src` was moved or renamed to `dst`.
    ///
    /// # Errors
    ///
    /// Returns an error when `dst` is relative, holds `..` or leads outside the configured
    /// sources, `src` is relative or holds `..`, or the database cannot be written.
    pub fn register_move(&self, src: &Path, dst: &Path, app_id: Option<&str>) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let dst = key_under_source(dst)?;
        let now = now_secs();
        let src_key = path_key(&spelled_source(src)?);
        let dst_key = path_key(&dst);
        let arrived = OriginRecord::arrived(
            &dst,
            OriginKind::MovedOrRenamed,
            OriginConfidence::Medium,
            now,
        );

        // The file is at `dst` by now: a rename nobody registered leaves its
        // record under an older name, found by the file itself.
        let moved = match select_record(conn, &src_key)? {
            Some(record) => Some(record),
            None => select_by_identity(conn, &dst)?,
        };
        let changes = conn.unchecked_transaction()?;
        // Whatever `dst` recorded was of a file this one took the place of.
        for gone in [
            Some(&dst_key),
            Some(&src_key),
            moved.as_ref().map(|old| &old.path),
        ]
        .into_iter()
        .flatten()
        {
            changes.execute("DELETE FROM file_origin WHERE path = ?1", params![gone])?;
        }
        let record = match moved {
            Some(record) => OriginRecord {
                path: arrived.path,
                fs: arrived.fs,
                ino: arrived.ino,
                born: arrived.born,
                updated_at: now,
                ..record
            },
            None => OriginRecord {
                source_app: app_id.map(str::to_string),
                source_path: Some(src_key),
                ..arrived
            },
        };
        upsert_record(&changes, &record)?;
        changes.commit()?;
        Ok(())
    }

    /// Records that `dst` was made from `src`.
    ///
    /// # Errors
    ///
    /// Returns an error when `dst` is relative, holds `..` or leads outside the configured
    /// sources, `src` is relative or holds `..`, or the database cannot be written.
    pub fn register_derived(&self, src: &Path, dst: &Path, app_id: Option<&str>) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        let dst = key_under_source(dst)?;
        let record = OriginRecord {
            source_app: app_id.map(str::to_string),
            source_path: Some(path_key(&spelled_source(src)?)),
            ..OriginRecord::arrived(
                &dst,
                OriginKind::DerivedFile,
                OriginConfidence::High,
                now_secs(),
            )
        };
        upsert_record(conn, &record)
    }

    pub(crate) fn register_web_download(&self, path: &Path, domain: &str) -> Result<()> {
        self.register_web_download_at(path, domain, now_secs())
    }

    /// The same, for a download whose date is known: from the list a browser
    /// keeps, where the file may have arrived months ago.
    pub(crate) fn register_web_download_at(
        &self,
        path: &Path,
        domain: &str,
        downloaded_at: i64,
    ) -> Result<()> {
        let Some(conn) = &self.conn else {
            return Ok(());
        };
        upsert_record(conn, &web_download(path, domain, downloaded_at)?)
    }

    /// The same for a whole list, in one transaction; a path outside the
    /// sources is left out.
    ///
    /// A browser's download list is thousands of rows, read in one go when the
    /// service starts. One at a time is one commit each against a database that
    /// syncs, thousands of them before the first file is even indexed.
    ///
    /// Returns how many were recorded.
    pub(crate) fn register_web_downloads_at(
        &self,
        downloads: &[(PathBuf, String, i64)],
    ) -> Result<usize> {
        let Some(conn) = &self.conn else {
            return Ok(0);
        };
        // Resolved before the write lock, which a stat on a network mount that
        // stopped answering would hold.
        let records: Vec<OriginRecord> = downloads
            .iter()
            .filter_map(|(path, domain, downloaded_at)| {
                web_download(path, domain, *downloaded_at).ok()
            })
            .collect();
        // `unchecked_transaction` because the connection is behind `&self`; the
        // store is single-threaded, which is what makes that safe here.
        let transaction = conn.unchecked_transaction()?;
        let mut recorded = 0;
        for record in &records {
            upsert_record(conn, record)?;
            if conn.changes() > 0 {
                recorded += 1;
            }
        }
        transaction.commit()?;
        Ok(recorded)
    }

    pub fn observe_recent_path(&self, path: &Path) {
        if !settings().enabled || !settings().watch_enabled || !settings().xattr_enabled {
            return;
        }
        if !should_probe_xdg_origin(path) {
            return;
        }
        let Some(domain) = read_xdg_origin_domain(path) else {
            return;
        };
        if let Err(e) = self.register_web_download(path, &domain) {
            log::debug!(
                "origin xattr registration failed for {}: {e:#}",
                path.display()
            );
        }
    }
}

pub struct OriginReader {
    path: PathBuf,
    conn: RefCell<Option<Connection>>,
}

impl OriginReader {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            conn: RefCell::new(None),
        }
    }

    /// Where the file at `path` came from; `None` when nothing is recorded of
    /// it or file origin is turned off.
    ///
    /// # Errors
    ///
    /// The store cannot be read, or holds another version's format.
    pub fn origin(&self, path: &Path) -> Result<Option<OriginProvenance>> {
        if !settings().enabled || !settings().query_enabled {
            return Ok(None);
        }
        let record = self.with_connection(|conn| select_record(conn, &path_key(path)))?;
        Ok(record.flatten().map(OriginRecord::into_provenance))
    }

    pub fn attach_summaries(&self, hits: &mut [Hit]) {
        if hits.is_empty() || !settings().enabled || !settings().query_enabled {
            return;
        }
        let paths: Vec<String> = hits.iter().map(|hit| hit.path.clone()).collect();
        let records = match self.with_connection(|conn| select_records(conn, &paths)) {
            Ok(records) => records.unwrap_or_default(),
            Err(error) => {
                log::warn!("results shown without their origins: {error:#}");
                return;
            }
        };
        for hit in hits {
            if let Some(origin_provenance) = records.get(&hit.path).cloned() {
                hit.origin = Some(OriginSummary::from(origin_provenance));
            }
        }
    }

    /// What `read` finds in the store, or `None` while there is no store.
    fn with_connection<T>(&self, read: impl FnOnce(&Connection) -> Result<T>) -> Result<Option<T>> {
        if !self.path.exists() {
            return Ok(None);
        }
        let mut conn = self.conn.borrow_mut();
        if conn.is_none() {
            *conn = open_reader(&self.path)?;
        }
        conn.as_ref().map(read).transpose()
    }
}

/// Forget every origin ever recorded in the database at `path`, also when
/// recording is turned off: what was recorded before is still on disk.
///
/// Rows are deleted rather than the file: the watcher may hold its own
/// connection and would keep writing into an unlinked inode.
pub(crate) fn forget_all(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let conn = open_writer(path)?;
    conn.execute("DELETE FROM file_origin", [])?;
    crate::catalogue::erase_deleted_rows(&conn)?;
    log::info!("every recorded file origin was forgotten");
    Ok(())
}

/// The origin store's tables and indexes, created when missing. `dev` stays,
/// unread, for the builds that record it.
const ORIGIN_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS meta (
        key TEXT PRIMARY KEY,
        value TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS file_origin (
        path TEXT PRIMARY KEY,
        dev INTEGER,
        ino INTEGER,
        fs INTEGER,
        born INTEGER,
        kind TEXT NOT NULL,
        confidence INTEGER NOT NULL,
        label TEXT NOT NULL,
        source_app TEXT,
        source_path TEXT,
        source_device_id TEXT,
        source_device_label TEXT,
        source_domain TEXT,
        first_seen_at INTEGER NOT NULL,
        updated_at INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_file_origin_kind_time
        ON file_origin(kind, first_seen_at DESC);
    CREATE INDEX IF NOT EXISTS idx_file_origin_fs_ino ON file_origin(fs, ino);
";

/// How long a writer waits for another writer's transaction. Two write here:
/// the watcher, at idle priority, and the connection threads that register
/// what desktop apps report. On a busy machine the scheduler can leave an
/// idle-priority thread off the CPU for a second in the middle of its
/// transaction, and a 25 ms wait then failed the app's registration
/// ("database is locked"), losing the origin. Each connection has its own
/// thread, so waiting holds up only the app that asked.
const WRITER_BUSY_WAIT: Duration = Duration::from_secs(5);

fn open_writer(path: &Path) -> Result<Connection> {
    let conn = sqlite::open_store(path, WRITER_BUSY_WAIT)?;
    let version = schema_version(&conn)?;
    if version == Some(SCHEMA_VERSION) {
        return Ok(conn);
    }
    if let Some(version) = version {
        anyhow::ensure!(version < SCHEMA_VERSION, unreadable_format(path, version));
        upgrade_first_format(&conn)?;
    }
    let transaction = Transaction::new_unchecked(&conn, TransactionBehavior::Immediate)?;
    transaction.execute_batch(ORIGIN_SCHEMA)?;
    transaction.execute(
        "INSERT INTO meta(key, value) VALUES ('schema_version', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [SCHEMA_VERSION],
    )?;
    transaction.commit()?;
    if version.is_none() {
        return Ok(conn);
    }
    // The connection that drops statistics keeps those it loaded.
    sqlite::open_store(path, WRITER_BUSY_WAIT)
}

/// The store at `path`, or `None` while the connection creating it has not
/// written its tables.
fn open_reader(path: &Path) -> Result<Option<Connection>> {
    let conn = sqlite::open_read_only(path, Duration::from_millis(25))?;
    let Some(version) = schema_version(&conn)? else {
        return Ok(None);
    };
    anyhow::ensure!(version == SCHEMA_VERSION, unreadable_format(path, version));
    Ok(Some(conn))
}

/// The format the store records; `None` before its tables exist.
fn schema_version(conn: &Connection) -> Result<Option<u32>> {
    let created: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'meta')",
        [],
        |row| row.get(0),
    )?;
    if !created {
        return Ok(None);
    }
    let recorded: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    recorded
        .map(|version| {
            version
                .parse()
                .with_context(|| format!("the origin store's format reads {version:?}"))
        })
        .transpose()
}

fn unreadable_format(path: &Path, version: u32) -> String {
    format!(
        "{} is in format {version}, and this version of big-search reads format {SCHEMA_VERSION}",
        path.display()
    )
}

/// Bring a store in format 1 to the columns of format 2. Run again after an
/// interruption, it does what is left.
fn upgrade_first_format(conn: &Connection) -> Result<()> {
    add_identity_columns(conn)?;
    // Lookups go by key or by one index and need no statistics: those taken
    // while the store was small have every lookup read the whole table once it
    // grows.
    conn.execute_batch(
        "DROP INDEX IF EXISTS idx_file_origin_dev_ino;
         DROP TABLE IF EXISTS sqlite_stat1;
         DROP TABLE IF EXISTS sqlite_stat4;",
    )?;
    Ok(())
}

/// Add the [`crate::history::identity`] columns, once, to a store that recorded
/// `st_dev` (btrfs draws it anew per mount): only a row whose path still holds
/// the file it recorded gets one. `dev` stays, unread, for older builds.
#[expect(
    clippy::disallowed_methods,
    reason = "kept: compares the st_dev an older build recorded"
)]
fn add_identity_columns(conn: &Connection) -> Result<()> {
    let has_fs = || -> rusqlite::Result<bool> {
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('file_origin') WHERE name = 'fs')",
            [],
            |row| row.get(0),
        )
    };
    if has_fs()? {
        return Ok(());
    }
    // Read before the write lock: a recorded path on a network mount that
    // stopped answering blocks its stat, and every other writer with it.
    let recorded: Vec<(String, i64, i64)> = conn
        .prepare(
            "SELECT path, dev, ino FROM file_origin WHERE dev IS NOT NULL AND ino IS NOT NULL",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let identified: Vec<_> = recorded
        .into_iter()
        .filter_map(|(path, dev, ino)| {
            let metadata = std::fs::symlink_metadata(&path).ok()?;
            if metadata.dev().cast_signed() != dev || metadata.ino().cast_signed() != ino {
                return None;
            }
            let (fs, _, born) = crate::history::identity(Path::new(&path), &metadata).ok()?;
            Some((path, dev, ino, fs, born))
        })
        .collect();
    // Immediate, and asked again: another connection opening the store may
    // have added them while this one waited for the lock.
    let transaction = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    if has_fs()? {
        return Ok(());
    }
    transaction.execute_batch(
        "ALTER TABLE file_origin ADD COLUMN fs INTEGER;
         ALTER TABLE file_origin ADD COLUMN born INTEGER;",
    )?;
    {
        // Only a row still as it was read: another writer may have replaced it.
        let mut identify = transaction.prepare(
            "UPDATE file_origin SET fs = ?4, born = ?5 WHERE path = ?1 AND dev = ?2 AND ino = ?3",
        )?;
        for (path, dev, ino, fs, born) in identified {
            identify.execute(params![path, dev, ino, fs, born])?;
        }
    }
    transaction.commit()?;
    Ok(())
}

/// Insert or replace the record for `record.path`.
///
/// A web download never replaces a record of another kind: the browser's list
/// and the xattr only name a path, and a file that took a deleted download's
/// name keeps the origin it was given when it arrived.
fn upsert_record(conn: &Connection, record: &OriginRecord) -> Result<()> {
    conn.execute(
        "
        INSERT INTO file_origin (
            path, fs, ino, kind, confidence, label, source_app, source_path,
            source_device_id, source_device_label, source_domain, first_seen_at,
            updated_at, born
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
        ON CONFLICT(path) DO UPDATE SET
            dev = NULL,
            fs = excluded.fs,
            ino = excluded.ino,
            born = excluded.born,
            kind = excluded.kind,
            confidence = excluded.confidence,
            label = excluded.label,
            source_app = excluded.source_app,
            source_path = excluded.source_path,
            source_device_id = excluded.source_device_id,
            source_device_label = excluded.source_device_label,
            source_domain = excluded.source_domain,
            first_seen_at = excluded.first_seen_at,
            updated_at = excluded.updated_at
        WHERE excluded.kind <> 'web_download' OR file_origin.kind = 'web_download'
        ",
        params![
            record.path,
            record.fs,
            record.ino,
            record.kind.as_str(),
            record.confidence as u8,
            // `label()` builds the sentence on read; the column stays, empty,
            // for the older builds that still read it.
            "",
            record.source_app,
            record.source_path,
            record.source_device_id,
            record.source_device_label,
            record.source_domain,
            record.first_seen_at,
            record.updated_at,
            record.born,
        ],
    )?;
    Ok(())
}

/// The columns `row_to_record` reads, in its positional order: a query listing
/// them differently would silently swap fields.
const RECORD_COLUMNS: &str = "path, fs, ino, kind, confidence, source_app, \
     source_path, source_device_id, source_device_label, source_domain, \
     first_seen_at, updated_at, born";

fn select_record(conn: &Connection, path: &str) -> Result<Option<OriginRecord>> {
    let by_path = conn
        .query_row(
            &format!("SELECT {RECORD_COLUMNS} FROM file_origin WHERE path = ?1"),
            params![path],
            row_to_record,
        )
        .optional()?;
    if by_path.is_some() {
        return Ok(by_path);
    }
    // Renamed, or moved by something that did not tell us. The file is the same
    // file (same filesystem, inode and birth), and where it came from did not
    // change because somebody gave it a different name.
    select_by_identity(conn, Path::new(path))
}

/// The record for whatever file now sits at `path`, found by its identity on
/// disk rather than by its name.
fn select_by_identity(conn: &Connection, path: &Path) -> Result<Option<OriginRecord>> {
    let Some((fs, ino, born)) = identity_of(path) else {
        return Ok(None);
    };
    conn.query_row(
        &format!(
            "SELECT {RECORD_COLUMNS} FROM file_origin
              WHERE fs = ?1 AND ino = ?2 AND (born IS NULL OR ?3 IS NULL OR born = ?3)
              ORDER BY updated_at DESC LIMIT 1"
        ),
        params![fs, ino, born],
        row_to_record,
    )
    .optional()
    .map_err(Into::into)
}

/// How many unmatched paths are looked up by identity (one `stat` each) per
/// request; `-a --origin` can ask about a hundred thousand at once.
const IDENTITY_FALLBACK_LIMIT: usize = 256;

fn select_records(
    conn: &Connection,
    paths: &[String],
) -> Result<HashMap<String, OriginProvenance>> {
    if paths.is_empty() {
        return Ok(HashMap::new());
    }
    let placeholders = (0..paths.len()).map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!("SELECT {RECORD_COLUMNS} FROM file_origin WHERE path IN ({placeholders})");
    // ast-grep-ignore: rust-sql-format (only the column constant and "?" placeholders are formatted; every value is bound)
    let mut stmt = conn.prepare(&sql)?;
    let records = stmt.query_map(params_from_iter(paths.iter()), row_to_record)?;
    let mut by_path = HashMap::with_capacity(paths.len());
    for record in records {
        let record = record?;
        by_path.insert(record.path.clone(), record.into_provenance());
    }
    attach_by_identity(conn, paths, &mut by_path)?;
    Ok(by_path)
}

/// Fill in the paths the name lookup missed by the file's identity (filesystem,
/// inode, birth), filed under the name asked for, so a renamed file keeps its
/// origin. Without birth times, a deleted download's origin can land on a new
/// file that reused its inode.
fn attach_by_identity(
    conn: &Connection,
    paths: &[String],
    found: &mut HashMap<String, OriginProvenance>,
) -> Result<()> {
    let identities: Vec<(&String, (i64, i64, Option<i64>))> = paths
        .iter()
        .filter(|path| !found.contains_key(*path))
        .take(IDENTITY_FALLBACK_LIMIT)
        .filter_map(|path| Some((path, identity_of(Path::new(path))?)))
        .collect();
    if identities.is_empty() {
        return Ok(());
    }
    let placeholders = (0..identities.len())
        .map(|_| "(?, ?)")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT {RECORD_COLUMNS} FROM file_origin
          WHERE (fs, ino) IN ({placeholders}) ORDER BY updated_at DESC"
    );
    // ast-grep-ignore: rust-sql-format (only the column constant and "?" placeholders are formatted; every value is bound)
    let mut stmt = conn.prepare(&sql)?;
    let values: Vec<i64> = identities
        .iter()
        .flat_map(|(_, (fs, ino, _))| [*fs, *ino])
        .collect();
    let records: Vec<OriginRecord> = stmt
        .query_map(params_from_iter(values.iter()), row_to_record)?
        .collect::<rusqlite::Result<_>>()?;
    for (path, (fs, ino, born)) in identities {
        let same_file = records.iter().find(|record| {
            record.fs == Some(fs)
                && record.ino == Some(ino)
                && (record.born.is_none() || born.is_none() || record.born == born)
        });
        if let Some(record) = same_file {
            found.insert(path.clone(), record.clone().into_provenance());
        }
    }
    Ok(())
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<OriginRecord> {
    let kind_text: String = row.get(3)?;
    let confidence: u8 = row.get(4)?;
    Ok(OriginRecord {
        path: row.get(0)?,
        fs: row.get(1)?,
        ino: row.get(2)?,
        born: row.get(12)?,
        kind: parse_kind(&kind_text),
        confidence: parse_confidence(confidence),
        source_app: row.get(5)?,
        source_path: row.get(6)?,
        source_device_id: row.get(7)?,
        source_device_label: row.get(8)?,
        source_domain: row.get(9)?,
        first_seen_at: row.get(10)?,
        updated_at: row.get(11)?,
    })
}

fn parse_kind(kind: &str) -> OriginKind {
    match kind {
        "web_download" => OriginKind::WebDownload,
        "removable_copy" => OriginKind::RemovableCopy,
        "network_copy" => OriginKind::NetworkCopy,
        "local_copy" => OriginKind::LocalCopy,
        "app_created" => OriginKind::AppCreated,
        "derived_file" => OriginKind::DerivedFile,
        "moved_or_renamed" => OriginKind::MovedOrRenamed,
        _ => OriginKind::Unknown,
    }
}

fn parse_confidence(confidence: u8) -> OriginConfidence {
    match confidence {
        3 => OriginConfidence::High,
        2 => OriginConfidence::Medium,
        _ => OriginConfidence::Low,
    }
}

/// The key of a file whose origin is recorded: under a source, symlinks
/// resolved as the catalogue keys it.
fn key_under_source(path: &Path) -> Result<PathBuf> {
    crate::settings::sources()
        .resolved_client_path(path)
        .with_context(|| {
            format!(
                "origin path is relative, holds .. or is outside the configured sources: {}",
                path.display()
            )
        })
}

/// The record of a download from `domain` at `downloaded_at`.
fn web_download(path: &Path, domain: &str, downloaded_at: i64) -> Result<OriginRecord> {
    let path = key_under_source(path)?;
    Ok(OriginRecord {
        source_domain: Some(domain.to_string()),
        first_seen_at: downloaded_at,
        ..OriginRecord::arrived(
            &path,
            OriginKind::WebDownload,
            OriginConfidence::High,
            now_secs(),
        )
    })
}

/// The file another one came from: anywhere, a device included, keyed as its
/// row would be so a move finds it.
fn spelled_source(path: &Path) -> Result<PathBuf> {
    crate::settings::sources()
        .client_row_key(path)
        .with_context(|| format!("origin source is relative or holds ..: {}", path.display()))
}

fn app_label(app_id: Option<&str>) -> String {
    match app_id {
        Some("big-text-editor") => "Text Editor".to_string(),
        Some("big-filemanager") => "File Manager".to_string(),
        Some("big-video-converter") => "Video Converter".to_string(),
        Some(id) => id.to_string(),
        None => "an application".to_string(),
    }
}

/// The identity of the file at `path`, link not followed; none when it
/// cannot be read.
fn identity_of(path: &Path) -> Option<(i64, i64, Option<i64>)> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    crate::history::identity(path, &metadata).ok()
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
