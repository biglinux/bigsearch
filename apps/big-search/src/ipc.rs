//! Server side of the big-indexd protocol: accept connections, admit same-UID
//! peers, parse newline-delimited versioned requests, and reply. The wire types
//! and the client live in the shared `big-indexd-client` crate; this module
//! only serves.
use crate::history::SharedHistory;
use crate::watch::{WatchControlCommand, WatchMessage};
use crate::{catalogue, config, index, origin, query, settings};
use anyhow::{Context, Result};
use big_indexd_client::{
    ErrorCode, FileVersion, IndexedRoot, Mode, PROTOCOL_VERSION, PairRequest, PathRequest,
    QueryRequest, RegisterCreatedRequest, Reply, Request, RequestBody,
};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use tantivy::IndexReader;

/// Handle the IPC thread uses to drive the watcher: deliver lifecycle commands and
/// read the live `paused` flag for `status`.
pub struct Control {
    pub commands: Sender<WatchMessage>,
    pub paused: Arc<AtomicBool>,
    pub activity: Arc<AtomicU8>,
    /// Files whose content extraction is deferred by the edit cooldown or by
    /// another process holding them busy; query and status replies carry it
    /// so a client can say content is still being indexed.
    pub pending_content: Arc<AtomicU64>,
    /// Folders the watcher could not watch.
    pub unwatched_dirs: Arc<AtomicU64>,
}

/// What the daemon answers from, shared by every connection.
pub struct Server {
    pub names: IndexReader,
    pub contents: IndexReader,
    pub control: Control,
    pub origin_db: PathBuf,
    pub state_db: PathBuf,
    /// The versions writer's own: only it knows whether reflinks work and
    /// whether space ran out.
    pub history: SharedHistory,
}

/// Upper bound on a single request line. A query is a few bytes; this only refuses a
/// client that streams an endless line (local DoS; the socket is 0600, same-user).
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

/// Connections served at once. Each costs a thread; the clients are a CLI and a
/// couple of desktop integrations, so this is generous and still bounds a client
/// that leaks connections.
const MAX_LIVE_CONNECTIONS: usize = 16;

/// How long a connection may sit silent before we hang up. Clients are allowed to
/// keep a connection open between a user's keystrokes, so this is minutes rather
/// than seconds; it only reclaims threads from clients that died without closing.
const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a reply may take to drain. Bounds a client that connects, asks, then
/// stops reading: without it that client owns its thread forever.
const WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

const fn ok() -> Reply {
    Reply::Ok {
        v: PROTOCOL_VERSION,
    }
}

fn refusal(code: ErrorCode, message: impl Into<String>) -> Reply {
    Reply::Error {
        v: PROTOCOL_VERSION,
        code,
        message: message.into(),
    }
}

/// The reply to a request that could not be carried out.
fn failure(message: impl Into<String>) -> Reply {
    refusal(ErrorCode::Failed, message)
}

impl Server {
    /// Serve requests on `sock` until killed. A client may send several
    /// newline-delimited requests on one connection. Only peers of this user
    /// are admitted, on top of the socket's 0600.
    ///
    /// # Errors
    ///
    /// Returns an error when the socket cannot be prepared or bound.
    pub fn serve(self, sock: &Path) -> Result<()> {
        let listener = bind_private_socket(sock)?;
        // SAFETY: getuid(2) has no arguments and cannot fail.
        let own_uid = unsafe { libc::getuid() };
        let server = Arc::new(self);
        for stream in listener.incoming() {
            let stream = match stream {
                Ok(stream) => stream,
                Err(e) => {
                    log::warn!("accept error: {e}");
                    // Out of descriptors or memory: the pending connection stays
                    // queued and accept fails again at once, so wait for a
                    // connection thread to finish instead of spinning.
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                    ) {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                    }
                    continue;
                }
            };
            if peer_uid(&stream) != Some(own_uid) {
                log::warn!("rejected connection from a different uid");
                continue;
            }
            let _ = stream.set_read_timeout(Some(IDLE_TIMEOUT));
            let _ = stream.set_write_timeout(Some(WRITE_TIMEOUT));
            // Each live connection holds the server, as this loop does.
            if Arc::strong_count(&server) > MAX_LIVE_CONNECTIONS {
                refuse_busy(stream);
                continue;
            }
            // One thread per connection: served here, a client holding its
            // connection open, which the client crate supports, would block every
            // other client, and a panic would take the whole daemon down.
            let connection = Connection::new(server.clone());
            let spawned = std::thread::Builder::new()
                .name("ipc-conn".into())
                .spawn(move || {
                    if let Err(e) = connection.serve(stream) {
                        log::warn!("connection error: {e:#}");
                    }
                });
            if let Err(e) = spawned {
                log::warn!("could not spawn connection thread: {e}");
            }
        }
        Ok(())
    }

    fn status(&self) -> Reply {
        let control = &self.control;
        let paused = control.paused.load(Ordering::Relaxed);
        Reply::Status {
            v: PROTOCOL_VERSION,
            indexed: index::document_count(&self.names),
            paused,
            activity: crate::watch::activity_label(
                paused,
                control.activity.load(Ordering::Relaxed),
            )
            .to_string(),
            capabilities: daemon_capabilities(&self.contents),
            pending_content: control.pending_content.load(Ordering::Relaxed),
            content_docs: index::document_count(&self.contents),
            name_index_bytes: flat_directory_file_bytes(&config::index_dir()),
            content_index_bytes: flat_directory_file_bytes(&config::content_index_dir()),
            unwatched_dirs: control.unwatched_dirs.load(Ordering::Relaxed),
            version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

/// Create the folder of the socket, or refuse one that others could change.
///
/// # Errors
///
/// `dir` cannot be created or made private, is a link, or is another user's.
pub fn ensure_private_socket_dir(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    // Must be ours, a real directory, and private: clients do not
    // authenticate the server, so whoever owns the directory could replace
    // the socket. The runtime directory comes from the environment, which
    // the daemon does not control.
    //
    // Checked before the chmod, and with `symlink_metadata`: the other order
    // followed a planted symlink and changed the mode of someone else's
    // directory on the way to refusing.
    let entry =
        std::fs::symlink_metadata(dir).with_context(|| format!("stat {}", dir.display()))?;
    if entry.file_type().is_symlink() {
        anyhow::bail!("{} is a symlink; refusing to bind inside it", dir.display());
    }
    // SAFETY: getuid is always safe; it reads the calling process's own uid.
    let us = unsafe { libc::getuid() };
    if entry.uid() != us {
        anyhow::bail!(
            "{} is owned by uid {}, not us ({us})",
            dir.display(),
            entry.uid()
        );
    }
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        .with_context(|| format!("restrict {}", dir.display()))?;
    Ok(())
}

/// Bind the socket in a runtime directory that only this user can reach.
fn bind_private_socket(sock: &Path) -> Result<UnixListener> {
    if let Some(dir) = sock.parent() {
        ensure_private_socket_dir(dir)?;
    }
    // A socket left by a stopped daemon; the bind below reports what stays.
    let _ = std::fs::remove_file(sock);
    let listener = UnixListener::bind(sock).with_context(|| format!("bind {}", sock.display()))?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))
        .context("socket perms 0600")?;
    log::info!(
        "listening on {} (protocol v{PROTOCOL_VERSION})",
        sock.display()
    );
    Ok(listener)
}

/// Say so instead of closing silently: a bare EOF looks to the client like a
/// crashed daemon, and the caller cannot tell "busy" from "gone".
fn refuse_busy(mut s: UnixStream) {
    log::warn!("refusing connection: {MAX_LIVE_CONNECTIONS} already live");
    let busy = refusal(
        ErrorCode::Busy,
        format!("daemon busy: {MAX_LIVE_CONNECTIONS} connections already open"),
    );
    let _ = serde_json::to_writer(&mut s, &busy);
    let _ = s.write_all(b"\n");
}

/// The user the connected peer runs as (`SO_PEERCRED`).
fn peer_uid(stream: &UnixStream) -> Option<libc::uid_t> {
    // SAFETY: an all-zero `ucred` is a valid value of the C struct.
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the fd is the stream's, alive for the call; `cred` and `len` are
    // valid for writes of the size `len` states.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast(),
            &mut len,
        )
    };
    (rc == 0).then_some(cred.uid)
}

/// Read one line into `line`, its end included, and return its length: 0 once
/// the client closed the connection.
fn read_capped_line(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<usize> {
    line.clear();
    let read = reader.take(MAX_REQUEST_BYTES + 1).read_until(b'\n', line)?;
    if read as u64 > MAX_REQUEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "request line exceeds maximum size",
        ));
    }
    Ok(read)
}

/// The command `text` asks for, or the reply that refuses it. A request in
/// another version of the protocol need not decode, and is told the version.
fn read_request(text: &str) -> std::result::Result<RequestBody, Reply> {
    #[derive(serde::Deserialize)]
    struct Versioned {
        v: u32,
    }
    let request = serde_json::from_str::<Request>(text);
    let asked = match &request {
        Ok(request) => Some(request.v),
        Err(_) => serde_json::from_str::<Versioned>(text)
            .ok()
            .map(|request| request.v),
    };
    if let Some(asked) = asked.filter(|asked| *asked != PROTOCOL_VERSION) {
        return Err(refusal(
            ErrorCode::UnsupportedVersion,
            format!("unsupported protocol v{asked}; daemon speaks v{PROTOCOL_VERSION}"),
        ));
    }
    match request {
        Ok(request) => Ok(request.body),
        Err(e) => Err(refusal(ErrorCode::BadRequest, format!("bad request: {e}"))),
    }
}

/// One client's connection. The readers are its own: each keeps a store open
/// from its first use, and none can be shared between threads.
struct Connection {
    server: Arc<Server>,
    origins: origin::OriginReader,
    catalogue: catalogue::CatalogueReader,
}

impl Connection {
    fn new(server: Arc<Server>) -> Self {
        Self {
            origins: origin::OriginReader::new(server.origin_db.clone()),
            catalogue: catalogue::CatalogueReader::new(&server.state_db),
            server,
        }
    }

    /// Answer the requests of `stream` until the client closes it.
    fn serve(&self, stream: UnixStream) -> Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        // `serde_json::to_writer` emits every brace, key and comma as its own
        // `write`: thousands of system calls for one reply on a bare socket.
        let mut out = std::io::BufWriter::new(stream);
        let mut line = Vec::new();
        while read_capped_line(&mut reader, &mut line)? > 0 {
            let request_text = String::from_utf8_lossy(&line);
            let request_text = request_text.trim();
            if request_text.is_empty() {
                continue;
            }
            let reply = match read_request(request_text) {
                Ok(body) => self.answer(body),
                Err(refused) => refused,
            };
            serde_json::to_writer(&mut out, &reply)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
        Ok(())
    }

    // shape: maps fields: each request to the reply that answers it.
    fn answer(&self, body: RequestBody) -> Reply {
        let control = &self.server.control;
        let history = &self.server.history;
        match body {
            RequestBody::Query(request) => self.query(&request),
            RequestBody::Origin(request) => match self.origins.origin(Path::new(&request.path)) {
                Ok(origin) => Reply::Origin {
                    v: PROTOCOL_VERSION,
                    origin,
                },
                Err(e) => failure(format!("origins cannot be read: {e:#}")),
            },
            RequestBody::RegisterCopy(request) => {
                register_pair(origin::OriginWriter::register_copy, &request)
            }
            RequestBody::RegisterMove(request) => {
                register_pair(origin::OriginWriter::register_move, &request)
            }
            RequestBody::RegisterDerived(request) => {
                register_pair(origin::OriginWriter::register_derived, &request)
            }
            RequestBody::RegisterCreated(RegisterCreatedRequest { path, app_id }) => {
                register_origin(|writer| {
                    writer.register_created(Path::new(&path), app_id.as_deref())
                })
            }
            RequestBody::Status => self.server.status(),
            // The watcher applies a command between two batches, so the reply says
            // it was taken, not that it is done. The flag changes here: a request
            // right after this one sees the new state.
            RequestBody::Pause => {
                control.paused.store(true, Ordering::Relaxed);
                send_control_command(control, WatchControlCommand::Pause)
            }
            RequestBody::Resume => {
                control.paused.store(false, Ordering::Relaxed);
                send_control_command(control, WatchControlCommand::Resume)
            }
            RequestBody::Rescan | RequestBody::Rebuild
                if control.paused.load(Ordering::Relaxed) =>
            {
                refusal(
                    ErrorCode::Paused,
                    "indexing is paused; run `big-search resume` first",
                )
            }
            RequestBody::Rescan => send_control_command(control, WatchControlCommand::Rescan),
            RequestBody::Rebuild => send_control_command(control, WatchControlCommand::Rebuild),
            RequestBody::Reindex(request) => reindex_reply(control, request),
            // Done here so the reply says whether the rows are gone.
            RequestBody::ClearOrigin => clear_origin_reply(),
            RequestBody::Versions(request) => versions_reply(history, request),
            // Done here and not by the worker: a file manager asks for this right
            // before it overwrites the document, and waits for the answer.
            RequestBody::SaveVersion(request) => save_version_reply(history, request),
            RequestBody::ForgetVersions(request) => {
                let Some(spellings) = version_spellings(&request.path) else {
                    return outside_sources(&request.path, "is relative or holds ..");
                };
                // The file the path leads to now, resolved once with the keys: its
                // versions kept under a path it had before go too.
                let resolved = spellings.get(1).map(PathBuf::as_path);
                history_reply(history.forget(&spellings, resolved))
            }
            RequestBody::ClearHistory => history_reply(history.lock().forget_everything()),
            RequestBody::Sources => Reply::Sources {
                v: PROTOCOL_VERSION,
                roots: indexed_roots(),
            },
        }
    }

    fn query(&self, request: &QueryRequest) -> Reply {
        let control = &self.server.control;
        let wants_content = matches!(request.mode, Mode::Content | Mode::Both);
        if wants_content {
            // A content search is the strongest signal that deferred bodies
            // are wanted now: nudge the watcher to extract them, cooldown-free.
            let _ = control.commands.send(WatchMessage::ControlCommand(
                WatchControlCommand::WarmContent,
            ));
        }
        let indexes = query::QueryIndexes {
            name: &self.server.names,
            content: Some(&self.server.contents),
            catalogue: &self.catalogue,
        };
        match query::run_query(
            indexes,
            &request.q,
            request.mode,
            &request.filter,
            &request.page,
            request.include_origin,
            Some(&self.origins),
        ) {
            Ok(mut outcome) => {
                if wants_content {
                    outcome.content_pending = control.pending_content.load(Ordering::Relaxed);
                }
                Reply::Query {
                    v: PROTOCOL_VERSION,
                    outcome,
                }
            }
            Err(e) => failure(format!("query failed: {e:#}")),
        }
    }
}

fn outside_sources(path: &str, why: &str) -> Reply {
    refusal(ErrorCode::OutsideSources, format!("{path} {why}"))
}

fn register_pair(
    register: fn(&origin::OriginWriter, &Path, &Path, Option<&str>) -> Result<()>,
    PairRequest { src, dst, app_id }: &PairRequest,
) -> Reply {
    register_origin(|writer| register(writer, Path::new(src), Path::new(dst), app_id.as_deref()))
}

fn reindex_reply(control: &Control, request: PathRequest) -> Reply {
    if control.paused.load(Ordering::Relaxed) {
        return refusal(ErrorCode::Paused, "indexing is paused");
    }
    // A forced read walks and watches the path: never one the person
    // did not ask to have searched, nor one relative to the daemon.
    let Some(path) = settings::sources().resolved_client_path(Path::new(&request.path)) else {
        return outside_sources(&request.path, "is not in a searched folder");
    };
    send_control_command(control, WatchControlCommand::ReindexPath(path))
}

fn clear_origin_reply() -> Reply {
    match origin::forget_all(&config::origin_db_path()) {
        Ok(()) => ok(),
        Err(e) => failure(format!("origins could not be forgotten: {e:#}")),
    }
}

fn versions_reply(history: &SharedHistory, request: PathRequest) -> Reply {
    let Some(spellings) = version_spellings(&request.path) else {
        return outside_sources(&request.path, "is relative or holds ..");
    };
    let versions = match history.versions(&spellings) {
        Ok(versions) => versions,
        Err(e) => return failure(format!("versions: {e:#}")),
    };
    let versions = versions
        .into_iter()
        .map(|version| FileVersion {
            id: version.id,
            saved_at: version.saved_at,
            size: version.size,
            reason: version.reason.as_str().to_string(),
            object: version.object.to_string_lossy().into_owned(),
            was_named: version.was_named,
        })
        .collect();
    let store = history.lock();
    Reply::Versions {
        v: PROTOCOL_VERSION,
        versions,
        unavailable: match store.support() {
            crate::history::Support::Unavailable(reason) => reason.as_str().to_string(),
            _ => String::new(),
        },
        paused_for_space: store.is_paused_for_space(),
    }
}

/// The keys a client path may have versions under, in order: as spelled (a
/// stored key was a real path when kept, and a symlink put in its place later
/// leads to another document), then resolved inside a source, as
/// [`save_version_reply`] keys it. `None` when relative or holding `..`.
fn version_spellings(path: &str) -> Option<Vec<PathBuf>> {
    let spelled = settings::normalized_client_path(Path::new(path))?;
    let resolved = settings::sources().resolved_client_path(&spelled);
    Some(std::iter::once(spelled).chain(resolved).collect())
}

fn save_version_reply(history: &SharedHistory, request: PathRequest) -> Reply {
    // The copy reads the file: never one outside the searched folders.
    let Some(path) = settings::sources().resolved_client_path(Path::new(&request.path)) else {
        return outside_sources(&request.path, "is not in a searched folder");
    };
    let spelled = settings::normalized_client_path(Path::new(&request.path));
    let checked = match spelled.filter(|spelled| *spelled != path) {
        Some(spelled) => history.check_restore_through(&spelled, &path),
        None => Ok(()),
    };
    history_reply(checked.and_then(|()| {
        history
            .save_version(&path, crate::history::Reason::BeforeRestore)
            .map(|_| ())
    }))
}

/// The catalogued directories. `content` is per source: off when `names_only`
/// is set globally or the source disables extraction.
fn indexed_roots() -> Vec<IndexedRoot> {
    let names_only = settings::names_only();
    settings::sources()
        .all()
        .iter()
        .map(|source| IndexedRoot {
            path: source.path.to_string_lossy().into_owned(),
            name: source.name.clone(),
            content: !names_only && source.content,
            available: settings::is_available(source),
        })
        .collect()
}

fn flat_directory_file_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries {
        let Ok(entry) = entry else {
            return 0;
        };
        // The index deletes merged segments while it is listed.
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return 0,
        };
        if metadata.is_file() {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

// shape: declares a view: what this daemon answers beyond the first protocol v2.
fn daemon_capabilities(content_index: &IndexReader) -> Vec<String> {
    use big_indexd_client::{
        CONTENT_INDEX_MODE, EXTRACT_CAP, FILE_ORIGIN, FILE_ORIGIN_REGISTER, KIND_FILTER,
        LIST_FILTERED, LIST_LARGEST, MIME_FILTER, NAMES_ONLY, RESCAN, SOURCES,
    };
    let mut capabilities: Vec<String> = [
        SOURCES,
        LIST_FILTERED,
        LIST_LARGEST,
        MIME_FILTER,
        KIND_FILTER,
        RESCAN,
    ]
    .map(String::from)
    .to_vec();
    if origin::is_enabled() {
        capabilities.extend([FILE_ORIGIN, FILE_ORIGIN_REGISTER].map(String::from));
    }
    if settings::content_index_enabled() {
        let mode = index::stored_content_mode(content_index.searcher().index())
            .unwrap_or_else(settings::resolved_content_index_mode);
        let cap = settings::extract_max_mb_label();
        capabilities.push(format!("{CONTENT_INDEX_MODE}{}", mode.as_str()));
        capabilities.push(format!("{EXTRACT_CAP}{cap}"));
    } else {
        capabilities.push(NAMES_ONLY.to_string());
    }
    capabilities
}

fn register_origin(f: impl FnOnce(&origin::OriginWriter) -> Result<()>) -> Reply {
    match origin::OriginWriter::open(config::origin_db_path()).and_then(|writer| f(&writer)) {
        Ok(()) => ok(),
        Err(e) => failure(format!("origin registration failed: {e:#}")),
    }
}

fn send_control_command(control: &Control, control_command: WatchControlCommand) -> Reply {
    if control.activity.load(Ordering::Relaxed) == crate::watch::ACTIVITY_FAILED
        && matches!(
            control_command,
            WatchControlCommand::Rebuild | WatchControlCommand::ReindexPath(_)
        )
    {
        return failure("indexing failed; ask again after the service starts anew");
    }
    match control
        .commands
        .send(WatchMessage::ControlCommand(control_command))
    {
        Ok(()) => ok(),
        Err(_) => failure("watcher thread is gone; daemon is shutting down"),
    }
}

/// Answer a change of the versions store plainly.
fn history_reply(outcome: anyhow::Result<()>) -> Reply {
    match outcome {
        Ok(()) => ok(),
        Err(error) => failure(format!("{error:#}")),
    }
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests;
