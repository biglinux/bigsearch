//! The socket transport: one connection per call ([`Client`]), or one that is reused
//! ([`PersistentClient`]).

use crate::{
    ClientError, Filter, IndexedRoot, Mode, OriginProvenance, PROTOCOL_VERSION, Page, PairRequest,
    PathRequest, QueryOutcome, QueryRequest, RegisterCreatedRequest, Reply, Request, RequestBody,
    Status, Unavailable, VersionsAnswer,
};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long one read or write may block. A daemon that accepted the connection and then
/// stopped answering would otherwise hold the calling thread forever.
const IO_TIMEOUT: Duration = Duration::from_secs(15);

/// The largest reply read, far above the daemon's pages: `read_line` alone grows
/// without limit on a socket that never sends a newline.
const MAX_REPLY_BYTES: u64 = 8 * 1024 * 1024;

fn read_reply_line(reader: &mut impl BufRead, line: &mut String) -> Result<(), ClientError> {
    let read = reader.take(MAX_REPLY_BYTES).read_line(line)?;
    if read == 0 {
        return Err(ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "the index daemon closed the connection without answering",
        )));
    }
    if !line.ends_with('\n') {
        return Err(ClientError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the index daemon's reply passed the size limit without ending",
        )));
    }
    Ok(())
}

fn apply_deadlines(stream: &UnixStream, deadline: Duration) -> Result<(), ClientError> {
    stream.set_read_timeout(Some(deadline))?;
    stream.set_write_timeout(Some(deadline))?;
    Ok(())
}

/// The socket the daemon listens on: `$XDG_RUNTIME_DIR/biglinux/indexd.sock`.
///
/// `None` when `XDG_RUNTIME_DIR` is unset, empty or relative, as in a session started
/// by cron. There is no fallback in `/tmp`, where another local account could bind the
/// socket first: the client does not check who owns the one it connects to, and would
/// show that account's replies as results.
#[must_use]
pub fn default_socket() -> Option<PathBuf> {
    socket_in(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// An empty or relative value counts as unset, as the XDG specification has it: joined,
/// it would name a socket under the current folder.
fn socket_in(runtime: Option<std::ffi::OsString>) -> Option<PathBuf> {
    runtime
        .map(PathBuf::from)
        .filter(|runtime| runtime.is_absolute())
        .map(|runtime| runtime.join("biglinux").join("indexd.sock"))
}

/// A handle to the daemon that opens a connection for each call and keeps nothing
/// between them. A read or write that takes 15 seconds fails.
pub struct Client {
    sock: PathBuf,
}

struct PersistentConnection {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

/// A handle to the daemon that reuses one connection, for calls that come in runs.
pub struct PersistentClient {
    sock: PathBuf,
    connection: Option<PersistentConnection>,
    deadline: Duration,
}

impl Client {
    /// A client of the daemon at `sock`. Nothing connects before the first call.
    pub fn new(sock: impl Into<PathBuf>) -> Self {
        Client { sock: sock.into() }
    }

    /// A client of the daemon at [`default_socket`]; `None` when this session has none.
    #[must_use]
    pub fn connect_default() -> Option<Self> {
        default_socket().map(Client::new)
    }

    /// Whether a daemon accepts connections at the socket.
    #[must_use]
    pub fn is_available(&self) -> bool {
        UnixStream::connect(&self.sock).is_ok()
    }

    fn roundtrip(&self, body: RequestBody) -> Result<Reply, ClientError> {
        exchange(&mut connect(&self.sock, IO_TIMEOUT)?, &request_line(body)?)
    }

    /// Searches. The daemon filters, pages and fills in the metadata of the hits.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent, refuses, or answers
    /// with another kind of reply.
    pub fn query(
        &self,
        q: &str,
        mode: Mode,
        filter: Filter,
        page: Page,
    ) -> Result<QueryOutcome, ClientError> {
        self.run_query(q, mode, filter, page, false)
    }

    /// [`Client::query`], with the origin of each hit of the page.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent, refuses, or answers
    /// with another kind of reply.
    pub fn query_with_origin(
        &self,
        q: &str,
        mode: Mode,
        filter: Filter,
        page: Page,
    ) -> Result<QueryOutcome, ClientError> {
        self.run_query(q, mode, filter, page, true)
    }

    fn run_query(
        &self,
        q: &str,
        mode: Mode,
        filter: Filter,
        page: Page,
        include_origin: bool,
    ) -> Result<QueryOutcome, ClientError> {
        match self.roundtrip(RequestBody::Query(QueryRequest {
            q: q.to_string(),
            mode,
            filter,
            page,
            include_origin,
        }))? {
            Reply::Query { outcome, .. } => Ok(outcome),
            other => Err(ClientError::Protocol(format!(
                "expected query reply, got {other:?}"
            ))),
        }
    }

    /// The recorded origin of one file; `None` when there is none.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent, refuses, or answers
    /// with another kind of reply.
    pub fn origin(&self, path: &str) -> Result<Option<OriginProvenance>, ClientError> {
        match self.roundtrip(RequestBody::Origin(PathRequest {
            path: path.to_string(),
        }))? {
            Reply::Origin { origin, .. } => Ok(origin),
            other => Err(ClientError::Protocol(format!(
                "expected origin reply, got {other:?}"
            ))),
        }
    }

    /// Records that a file was copied. Call it once the copy succeeded.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn register_copy(
        &self,
        src: &str,
        dst: &str,
        app_id: Option<&str>,
    ) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::RegisterCopy(PairRequest {
            src: src.to_string(),
            dst: dst.to_string(),
            app_id: app_id.map(str::to_string),
        }))
    }

    /// Records that a file was moved or renamed. Call it once the move succeeded.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn register_move(
        &self,
        src: &str,
        dst: &str,
        app_id: Option<&str>,
    ) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::RegisterMove(PairRequest {
            src: src.to_string(),
            dst: dst.to_string(),
            app_id: app_id.map(str::to_string),
        }))
    }

    /// Records that a program created a file.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn register_created(&self, path: &str, app_id: Option<&str>) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::RegisterCreated(RegisterCreatedRequest {
            path: path.to_string(),
            app_id: app_id.map(str::to_string),
        }))
    }

    /// Records that a program made `dst` out of `src`.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn register_derived(
        &self,
        src: &str,
        dst: &str,
        app_id: Option<&str>,
    ) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::RegisterDerived(PairRequest {
            src: src.to_string(),
            dst: dst.to_string(),
            app_id: app_id.map(str::to_string),
        }))
    }

    /// What the daemon holds and is doing.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent, refuses, or answers
    /// with another kind of reply.
    pub fn status(&self) -> Result<Status, ClientError> {
        match self.roundtrip(RequestBody::Status)? {
            Reply::Status {
                indexed,
                paused,
                activity,
                capabilities,
                pending_content,
                content_docs,
                name_index_bytes,
                content_index_bytes,
                unwatched_dirs,
                version,
                ..
            } => Ok(Status {
                indexed,
                paused,
                activity: if activity.is_empty() {
                    if paused { "paused" } else { "indexing" }.to_string()
                } else {
                    activity
                },
                capabilities,
                pending_content,
                content_docs,
                name_index_bytes,
                content_index_bytes,
                unwatched_dirs,
                version,
            }),
            other => Err(ClientError::Protocol(format!(
                "expected status reply, got {other:?}"
            ))),
        }
    }

    /// The folders this daemon indexes.
    ///
    /// # Errors
    ///
    /// [`ClientError::Io`] when no daemon is listening, [`ClientError::Daemon`] from
    /// one that does not know the command. Neither means that nothing is indexed.
    pub fn sources(&self) -> Result<Vec<IndexedRoot>, ClientError> {
        match self.roundtrip(RequestBody::Sources)? {
            Reply::Sources { roots, .. } => Ok(roots),
            other => Err(ClientError::Protocol(format!(
                "expected sources reply, got {other:?}"
            ))),
        }
    }

    /// Forgets every recorded file origin.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn clear_origin(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::ClearOrigin)
    }

    /// The earlier versions kept for one document, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent, refuses, or answers with
    /// another kind of reply.
    pub fn versions(&self, path: &str) -> Result<VersionsAnswer, ClientError> {
        match self.roundtrip(RequestBody::Versions(PathRequest {
            path: path.to_string(),
        }))? {
            Reply::Versions {
                versions,
                unavailable,
                paused_for_space,
                ..
            } => Ok(VersionsAnswer {
                versions,
                unavailable: Unavailable::from_wire(&unavailable),
                paused_for_space,
            }),
            other => Err(ClientError::Protocol(format!(
                "expected versions reply, got {other:?}"
            ))),
        }
    }

    /// Keeps the current state of a document, before a version is restored over it.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses, including
    /// when the document exists but its current state could not be kept. Do not
    /// restore over the document after an error.
    pub fn save_version(&self, path: &str) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::SaveVersion(PathRequest {
            path: path.to_string(),
        }))
    }

    /// Forgets the versions of one document.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn forget_versions(&self, path: &str) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::ForgetVersions(PathRequest {
            path: path.to_string(),
        }))
    }

    /// Forgets every version of everything, also when versions are turned off.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn clear_history(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::ClearHistory)
    }

    /// Pauses indexing. Queries keep answering from the current index.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn pause(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::Pause)
    }

    /// Resumes indexing and catches up on what changed while it was paused.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn resume(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::Resume)
    }

    /// Reconciles the sources with the catalogue, for changes made while the service
    /// was stopped. The daemon refuses it while indexing is paused.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn rescan(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::Rescan)
    }

    /// Reads every source from the start. Queries keep answering meanwhile, from what
    /// is catalogued so far. The daemon refuses it while indexing is paused.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn rebuild(&self) -> Result<(), ClientError> {
        self.expect_ok(RequestBody::Rebuild)
    }

    fn expect_ok(&self, body: RequestBody) -> Result<(), ClientError> {
        ok_from(self.roundtrip(body)?)
    }
}

impl PersistentClient {
    /// A client of the daemon at `sock`. Nothing connects before the first call.
    pub fn new(sock: impl Into<PathBuf>) -> Self {
        Self {
            sock: sock.into(),
            connection: None,
            deadline: IO_TIMEOUT,
        }
    }

    /// A client of the daemon at [`default_socket`]; `None` when this session has none.
    #[must_use]
    pub fn connect_default() -> Option<Self> {
        default_socket().map(Self::new)
    }

    fn connection(&mut self) -> Result<&mut PersistentConnection, ClientError> {
        let connection = match self.connection.take() {
            Some(connection) => connection,
            None => connect(&self.sock, self.deadline)?,
        };
        Ok(self.connection.insert(connection))
    }

    /// Sends again only when a reused connection turns out closed: the daemon restarted
    /// or dropped it while idle. A timeout is not retried, so a stuck daemon costs one
    /// deadline. Any failure but the daemon's own error reply drops the connection, so
    /// a late answer is never read as the next one.
    fn roundtrip(&mut self, body: RequestBody) -> Result<Reply, ClientError> {
        let request_bytes = request_line(body)?;
        let reused = self.connection.is_some();
        let result = match exchange(self.connection()?, &request_bytes) {
            Err(ClientError::Io(error))
                if reused
                    && matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) =>
            {
                self.connection = None;
                exchange(self.connection()?, &request_bytes)
            }
            result => result,
        };
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, ClientError::Daemon { .. }))
        {
            self.connection = None;
        }
        result
    }

    /// Forgets the versions of one document. Emptying the Trash forgets many, and a
    /// connection for each would cost the daemon a thread each.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError`] when the daemon is absent or refuses.
    pub fn forget_versions(&mut self, path: &str) -> Result<(), ClientError> {
        ok_from(self.roundtrip(RequestBody::ForgetVersions(PathRequest {
            path: path.to_string(),
        }))?)
    }
}

fn ok_from(reply: Reply) -> Result<(), ClientError> {
    match reply {
        Reply::Ok { .. } => Ok(()),
        other => Err(ClientError::Protocol(format!(
            "expected ok reply, got {other:?}"
        ))),
    }
}

fn connect(sock: &Path, deadline: Duration) -> Result<PersistentConnection, ClientError> {
    let stream = UnixStream::connect(sock)?;
    apply_deadlines(&stream, deadline)?;
    let reader = BufReader::new(stream.try_clone()?);
    Ok(PersistentConnection { stream, reader })
}

/// One newline-terminated line, so the request goes out in one write.
fn request_line(body: RequestBody) -> Result<Vec<u8>, ClientError> {
    let mut line = serde_json::to_vec(&Request {
        v: PROTOCOL_VERSION,
        body,
    })?;
    line.push(b'\n');
    Ok(line)
}

fn exchange(
    connection: &mut PersistentConnection,
    request_bytes: &[u8],
) -> Result<Reply, ClientError> {
    let mut line = String::new();
    match connection.stream.write_all(request_bytes) {
        Ok(()) => read_reply_line(&mut connection.reader, &mut line)?,
        // A busy daemon says so and hangs up before it reads the request.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
            read_reply_line(&mut connection.reader, &mut line).map_err(|_| error)?;
        }
        Err(error) => return Err(error.into()),
    }
    match serde_json::from_str(line.trim())? {
        Reply::Error { code, message, .. } => Err(ClientError::Daemon { code, message }),
        reply => Ok(reply),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_line_capped() {
        let ceiling = usize::try_from(MAX_REPLY_BYTES).unwrap();
        let mut at_cap = vec![b'a'; ceiling - 1];
        at_cap.push(b'\n');
        let mut line = String::new();
        read_reply_line(&mut at_cap.as_slice(), &mut line).unwrap();
        assert_eq!(line.len(), ceiling);

        let mut past_cap = vec![b'a'; ceiling];
        past_cap.push(b'\n');
        let mut line = String::new();
        let refused = read_reply_line(&mut past_cap.as_slice(), &mut line);
        assert!(
            matches!(&refused, Err(ClientError::Io(error)) if error.kind() == io::ErrorKind::InvalidData),
            "{refused:?}"
        );
    }

    #[test]
    fn refusal_read_after_hangup() {
        let (stream, mut daemon) = UnixStream::pair().unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        daemon
            .write_all(b"{\"kind\":\"error\",\"v\":2,\"code\":\"busy\",\"message\":\"full\"}\n")
            .unwrap();
        drop(daemon);
        let mut connection = PersistentConnection { stream, reader };
        let refused = exchange(&mut connection, b"{}\n");
        assert!(
            matches!(
                refused,
                Err(ClientError::Daemon {
                    code: crate::ErrorCode::Busy,
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    /// The kernel spends two deadlines on the write: one after the part that fits, one
    /// on the rest. Waiting for a reply too would add a third.
    #[test]
    fn unread_request_waits_no_reply() {
        let (stream, _daemon) = UnixStream::pair().unwrap();
        let deadline = Duration::from_millis(500);
        apply_deadlines(&stream, deadline).unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        let mut connection = PersistentConnection { stream, reader };
        let started = std::time::Instant::now();
        let sent = exchange(&mut connection, &vec![b'a'; 8 << 20]);
        assert!(matches!(sent, Err(ClientError::Io(_))), "{sent:?}");
        assert!(
            started.elapsed() < deadline * 5 / 2,
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn socket_needs_absolute_runtime() {
        for runtime in [None, Some(""), Some("run/user/1000")] {
            assert_eq!(socket_in(runtime.map(Into::into)), None, "{runtime:?}");
        }
        assert_eq!(
            socket_in(Some("/run/user/1000".into())),
            Some(PathBuf::from("/run/user/1000/biglinux/indexd.sock"))
        );
    }

    #[test]
    fn persistent_client_reuses_its_connection() {
        use std::os::unix::net::UnixListener;
        use std::thread;
        use std::time::{SystemTime, UNIX_EPOCH};

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        // In `/tmp`: a socket path must fit `sun_path` (108 bytes), and `TMPDIR` can be long.
        let socket_path = std::path::Path::new("/tmp").join(format!(
            "big-indexd-persistent-{}-{unique}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();

        let server_thread = thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let mut reader = BufReader::new(stream.try_clone()?);
            for _ in 0..2 {
                let mut request_line = String::new();
                reader.read_line(&mut request_line)?;
                assert!(request_line.contains("\"cmd\":\"forget_versions\""));
                writeln!(stream, "{{\"kind\":\"ok\",\"v\":2}}")?;
                stream.flush()?;
            }
            Ok(())
        });

        let mut client = PersistentClient::new(socket_path.clone());
        client.forget_versions("/a").unwrap();
        client.forget_versions("/b").unwrap();

        server_thread.join().unwrap().unwrap();
        let _ = std::fs::remove_file(socket_path);
    }

    #[test]
    fn silent_daemon_costs_one_deadline() {
        use std::os::unix::net::UnixListener;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        // In `/tmp`: a socket path must fit `sun_path` (108 bytes), and `TMPDIR` can be long.
        let socket_path = std::path::Path::new("/tmp")
            .join(format!("big-indexd-silent-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        // Takes the request and never answers. A second connection would be a resend.
        let server = std::thread::spawn({
            let done = done.clone();
            move || {
                let mut held = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    if let Ok((stream, _)) = listener.accept() {
                        held.push(stream);
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                held.len()
            }
        });

        let mut client = PersistentClient {
            deadline: Duration::from_secs(1),
            ..PersistentClient::new(socket_path.clone())
        };
        let (sent, outcome) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(client.forget_versions("/home/p/a")));
        // Half the default deadline: a client that ignores its own fails here instead
        // of holding the test.
        let outcome = outcome.recv_timeout(IO_TIMEOUT / 2);
        done.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_file(&socket_path);
        assert!(
            matches!(outcome, Ok(Err(ClientError::Io(_)))),
            "{outcome:?}"
        );
        assert_eq!(server.join().unwrap(), 1);
    }
}
