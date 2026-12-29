//! Client and wire types for the big-indexd (big-search) Unix-socket protocol.
//!
//! `serde` and `std` only, so graphical clients (the desktop, the file manager)
//! never link the index engine. The daemon (`big-search`) depends on these same
//! types, so the wire format cannot drift between server and client; the
//! crate's `README.md` states the contract.
//!
//! ```rust,no_run
//! # use std::io::{BufRead, BufReader, Write};
//! # use std::os::unix::net::UnixListener;
//! # use std::thread;
//! use big_indexd_client::{Client, Filter, Mode, Page};
//! # let socket_path = std::env::temp_dir().join(format!("big-indexd-doc-{}.sock", std::process::id()));
//! # let _ = std::fs::remove_file(&socket_path);
//! # let listener = UnixListener::bind(&socket_path)?;
//! # let server_thread = thread::spawn(move || -> std::io::Result<()> {
//! #     let (mut stream, _) = listener.accept()?;
//! #     let mut request_line = String::new();
//! #     BufReader::new(stream.try_clone()?).read_line(&mut request_line)?;
//! #     stream.write_all(br#"{"kind":"query","v":2,"hits":[{"path":"/example/relatorio.pdf","name":"relatorio.pdf","score":1.0,"size":2048,"mtime":1,"ext":"pdf","source":"Example","available":true}],"total":1,"next_offset":null}"#)?;
//! #     stream.write_all(b"\n")?;
//! #     Ok(())
//! # });
//! let client = Client::new(socket_path.clone());
//! let query_page = client.query("relatorio", Mode::Both, Filter { ext: vec!["pdf".into()], ..Default::default() }, Page { offset: 0, limit: 50 })?;
//! for hit in &query_page.hits {
//!     println!("{} ({} bytes)", hit.path, hit.size);
//! }
//! # server_thread.join().unwrap()?;
//! # std::fs::remove_file(socket_path).ok();
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use serde::{Deserialize, Serialize};
use std::io;

mod client;

pub use client::{Client, PersistentClient, default_socket};

/// Wire protocol version understood by this client.
pub const PROTOCOL_VERSION: u32 = 2;

/// How many candidates the daemon considers before filtering and paging.
///
/// Part of the wire contract rather than an implementation detail of the daemon,
/// because in every mode but `list` and `largest` [`QueryOutcome::total`] is
/// capped at it, so a caller cannot tell an exact count from a floor without
/// knowing this number. A total below it is how many matched, within what
/// [`QueryOutcome::total`] says about paged counts; a total equal to it means
/// "this many, and possibly far more", and a surface that prints it as an exact
/// figure is stating something nobody established. A `list` or `largest` page
/// is also at most this long.
pub const CANDIDATE_CEILING: usize = 5_000;

/// The most characters of [`QueryRequest::q`] the daemon searches for: it stops
/// at the last whole word within them, so a longer text finds at least what the
/// whole of it would.
pub const MAX_QUERY_CHARS: usize = 256;

/// Short origin/provenance summary attached to visible hits only when requested.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq, Eq)]
pub struct OriginSummary {
    pub kind: String,
    pub confidence: u8,
    pub label: String,
    pub first_seen_at: i64,
}

/// Full origin/provenance detail for a single path.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq, Eq)]
pub struct OriginProvenance {
    /// How the file arrived: `web_download`, `removable_copy`,
    /// `network_copy`, `local_copy`, `moved_or_renamed`, `app_created` or
    /// `derived_file`. The service may send others; a reader shows nothing
    /// for a kind it does not know.
    pub kind: String,
    pub confidence: u8,
    pub label: String,
    /// When the service first recorded the file, in seconds since 1970; 0
    /// when unknown.
    pub first_seen_at: i64,
    /// The program that made the file, for `app_created`.
    #[serde(default)]
    pub source_app: Option<String>,
    /// The file it was copied, moved or taken out of.
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub source_device_id: Option<String>,
    /// The name of the disk or network computer it was copied from.
    #[serde(default)]
    pub source_device_label: Option<String>,
    /// The site it was downloaded from, for `web_download`.
    #[serde(default)]
    pub source_domain: Option<String>,
}

impl From<OriginProvenance> for OriginSummary {
    fn from(origin_provenance: OriginProvenance) -> Self {
        Self {
            kind: origin_provenance.kind,
            confidence: origin_provenance.confidence,
            label: origin_provenance.label,
            first_seen_at: origin_provenance.first_seen_at,
        }
    }
}

/// Which index a hit was found through, so a GUI can explain a result whose
/// filename does not contain the query at all.
///
/// The daemon learns this while it merges the two searches in `search_both`.
/// Carrying it costs a single tag on a hit that already exists: no larger
/// index, no token positions, no stored bodies and no extra query.
///
/// `Body` does not mean "found in the document text": the content index also
/// holds extracted metadata and tags, so the claim is that the match came from
/// inside the file rather than from its name.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// The file name contains the query. The default, so a hit written by an
    /// older daemon, and every `name`-mode hit, reads as what it is.
    #[default]
    Name,
    /// Only the content/metadata index matched.
    Body,
    /// Both the name and the content matched.
    Both,
}

/// One search result, with metadata the daemon resolved so the GUI never stats.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Hit {
    /// Absolute path of the file.
    pub path: String,
    /// The file name, without its folder.
    pub name: String,
    #[serde(default)]
    pub score: f32,
    /// Which index this hit came through. Additive: a hit from an older daemon
    /// has no such field and defaults to [`MatchKind::Name`].
    #[serde(default)]
    pub match_kind: MatchKind,
    /// Size in bytes (0 = unknown).
    #[serde(default)]
    pub size: u64,
    /// Modification time, epoch seconds (0 = unknown).
    #[serde(default)]
    pub mtime: i64,
    /// Lowercase extension without the dot; empty for none.
    #[serde(default)]
    pub ext: String,
    /// Media type (`video/mp4`), from the name or, when the name cannot tell,
    /// the first bytes; empty when unknown or from an older daemon.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
    /// Display name of the source/device the hit lives on (empty if none).
    #[serde(default)]
    pub source: String,
    /// Whether the file is reachable right now. `false` ⇒ it lives on an offline
    /// removable/network source (`source` says which); `size`/`mtime` are then 0.
    #[serde(default)]
    pub available: bool,
    /// Optional historical origin/provenance summary, omitted unless requested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OriginSummary>,
}

/// Server-side result filter. `under`/`ext` are path-only; `mime` takes exact
/// types or `major/*` groups (daemons with the `mime-filter` capability);
/// `mtime`/`size` are inclusive `[min, max]` ranges; `kind` keeps folders or
/// everything else (daemons with the [`KIND_FILTER`] capability).
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Filter {
    /// Only paths inside this folder, at any depth; the folder itself is not
    /// inside it. `/` holds everything.
    #[serde(default)]
    pub under: Option<String>,
    /// Only these extensions, lowercase without the dot; empty for any.
    #[serde(default)]
    pub ext: Vec<String>,
    /// Only these MIME types (`application/pdf`) or groups (`image/*`);
    /// empty for any.
    #[serde(default)]
    pub mime: Vec<String>,
    /// Only modification times in `[from, to]`, epoch seconds.
    #[serde(default)]
    pub mtime: Option<[i64; 2]>,
    /// Only sizes in `[from, to]`, bytes.
    #[serde(default)]
    pub size: Option<[u64; 2]>,
    /// Left out when `None`, so a request without it reads the same to a
    /// daemon that predates it. Such a daemon ignores the field and answers
    /// both kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EntryKind>,
}

/// What [`Filter::kind`] keeps. A link to a folder is a folder.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Folder,
    /// Anything that is not a folder.
    File,
}

// The entries of [`Status::capabilities`]. One that ends in `:` is followed by
// its value.

/// The daemon answers [`RequestBody::Sources`].
pub const SOURCES: &str = "sources";
/// [`Mode::List`] obeys [`Filter::under`] and [`Filter::ext`].
pub const LIST_FILTERED: &str = "list-filtered";
/// The daemon answers [`Mode::Largest`].
pub const LIST_LARGEST: &str = "list-largest";
/// The daemon obeys [`Filter::mime`], and hits carry [`Hit::mime`].
pub const MIME_FILTER: &str = "mime-filter";
/// The daemon obeys [`Filter::kind`].
pub const KIND_FILTER: &str = "kind-filter";
/// The daemon answers [`RequestBody::Rescan`].
pub const RESCAN: &str = "rescan";
/// The daemon answers [`RequestBody::Origin`].
pub const FILE_ORIGIN: &str = "file_origin";
/// The daemon records the origins programs report, such as
/// [`RequestBody::RegisterCopy`].
pub const FILE_ORIGIN_REGISTER: &str = "file_origin_register";
/// The daemon keeps no content index: its [`Mode::Content`] and
/// [`Mode::Both`] searches find no file by its text.
pub const NAMES_ONLY: &str = "names-only";
/// How much the content index records of each word: `freqs` or `basic`.
pub const CONTENT_INDEX_MODE: &str = "content-index-mode:";
/// The most text read of one file.
pub const EXTRACT_CAP: &str = "extract-cap:";

/// Page window for virtual scrolling.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Page {
    /// How many results to skip, from the first.
    #[serde(default)]
    pub offset: usize,
    /// The most results to return; 50 when the field is absent.
    #[serde(default = "default_page_limit")]
    pub limit: usize,
}

fn default_page_limit() -> usize {
    50
}

impl Default for Page {
    fn default() -> Self {
        Page {
            offset: 0,
            limit: default_page_limit(),
        }
    }
}

/// One page of results plus scrollbar context.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct QueryOutcome {
    /// The results on this page, at most [`Page::limit`] of them.
    pub hits: Vec<Hit>,
    /// Matches after filtering.
    ///
    /// In the `name`, `content` and `both` modes it is capped at
    /// [`CANDIDATE_CEILING`]: equal to that ceiling means the real number is
    /// unknown and at least this large. In the `name` and `content` modes
    /// without date or size filters the daemon reads only the candidates a
    /// page needs and counts the rest from the index, so a total can run over
    /// what paging reaches: the last `next_offset` may return fewer hits than
    /// asked for, or none.
    ///
    /// In the `list` and `largest` modes without a `mime` or `kind` filter it
    /// is the exact number of catalogued files matching the filter, and may
    /// exceed the ceiling; hits come newest modification (`list`) or largest
    /// size (`largest`) first, and every match is reachable by paging with
    /// `next_offset`. A client that reads a total at or above the ceiling as
    /// "at least this many" is still right. With a `mime` or `kind` filter,
    /// both are unordered and capped like the other modes.
    ///
    /// Files deleted since they were indexed are counted in every mode, so a
    /// page can hold fewer hits than asked for while `next_offset` still
    /// advances by the full page.
    pub total: usize,
    /// Offset to request next, or `None` at the end.
    pub next_offset: Option<usize>,
    /// Approximate number of files whose content is not yet (re-)extracted
    /// because they changed recently or another program held them busy. `> 0`
    /// on a content/both query means results may be incomplete; the daemon has
    /// already been nudged to extract them, so a retry shortly will see them
    /// ("loading" hint for UIs).
    #[serde(default)]
    pub content_pending: u64,
    /// The search stopped at [`CANDIDATE_CEILING`] candidates before the
    /// folder, extension, type, date and size filters ran: matches past them
    /// were never read, so this page can miss some and `total` is a floor.
    /// Narrowing the query reaches them; paging does not.
    #[serde(default)]
    pub truncated: bool,
}

/// A versioned, command-tagged request.
#[derive(Serialize, Deserialize, Debug)]
pub struct Request {
    pub v: u32,
    #[serde(flatten)]
    pub body: RequestBody,
}

/// One command and its fields; the variant's name in snake case is `cmd` on
/// the wire.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum RequestBody {
    /// Search, or list what a filter keeps.
    Query(QueryRequest),
    /// The full origin of one file.
    Origin(PathRequest),
    /// A program copied a file.
    RegisterCopy(PairRequest),
    /// A program moved or renamed a file.
    RegisterMove(PairRequest),
    /// A program made a new file.
    RegisterCreated(RegisterCreatedRequest),
    /// A program made a file out of another, as an archive extracted.
    RegisterDerived(PairRequest),
    /// How big the index is and what the daemon is doing.
    Status,
    /// Stop indexing; queries keep answering from the current index.
    Pause,
    /// Index again, catching up on what changed while paused.
    Resume,
    /// Reconcile the sources with the catalogue without resuming: refused
    /// while indexing is paused.
    Rescan,
    /// Read every catalogued folder from the start: refused while indexing is
    /// paused.
    Rebuild,
    /// Index one path again although nothing about its size or modification
    /// time changed: the shape of a tag write, which lives in an extended
    /// attribute.
    Reindex(PathRequest),
    /// Which directories this daemon catalogues. See [`IndexedRoot`].
    Sources,
    /// Forget every recorded file origin. Done by the daemon because it holds
    /// the database open; unlinking the file would orphan its writes.
    ClearOrigin,
    /// The earlier versions kept for one document.
    Versions(PathRequest),
    /// Keep the state a document is in right now, e.g. before restoring an
    /// older version, so the restore can be undone.
    SaveVersion(PathRequest),
    /// Forget the versions of one document.
    ForgetVersions(PathRequest),
    /// Forget every version of everything.
    ClearHistory,
}

/// A request that names one file.
#[derive(Serialize, Deserialize, Debug)]
pub struct PathRequest {
    pub path: String,
}

/// One earlier version of a document.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub id: i64,
    /// When it was kept, in seconds since 1970.
    pub saved_at: i64,
    /// Its size in bytes.
    pub size: u64,
    /// `baseline`, `saved` or `before_restore`.
    pub reason: String,
    /// The file this version can be read from. Readable, never writable.
    pub object: String,
    /// The name the document had then, when it is not the name it has now.
    #[serde(default)]
    pub was_named: Option<String>,
}

/// What a query searches, or the order it lists in. The daemon refuses a mode it
/// does not know.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// The words of [`QueryRequest::q`] in file names.
    #[default]
    Name,
    /// The words in what the files say, their metadata and tags.
    Content,
    /// The words in either.
    Both,
    /// Everything [`QueryRequest::filter`] keeps, newest first; `q` is not read.
    List,
    /// Everything the filter keeps, largest first; `q` is not read. A folder is
    /// catalogued with its own size, so a [`Filter::size`] floor keeps folders
    /// out. For daemons with the [`LIST_LARGEST`] capability.
    Largest,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct QueryRequest {
    /// The words to search for, up to [`MAX_QUERY_CHARS`].
    pub q: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub filter: Filter,
    #[serde(default)]
    pub page: Page,
    #[serde(default)]
    pub include_origin: bool,
}

/// A file a program made out of another: copied, moved or derived.
#[derive(Serialize, Deserialize, Debug)]
pub struct PairRequest {
    pub src: String,
    pub dst: String,
    /// The program that did it, by its desktop entry's name.
    #[serde(default)]
    pub app_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct RegisterCreatedRequest {
    pub path: String,
    #[serde(default)]
    pub app_id: Option<String>,
}

/// A versioned reply; `kind` discriminates. Each carries `v`, the protocol
/// version the daemon speaks.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    /// The answer to [`RequestBody::Query`].
    Query {
        v: u32,
        /// The page of results.
        #[serde(flatten)]
        outcome: QueryOutcome,
    },
    /// The answer to [`RequestBody::Status`]; [`Status`] says what each field
    /// holds.
    Status {
        v: u32,
        /// Entries in the catalogue.
        indexed: u64,
        /// Indexing is paused.
        paused: bool,
        /// What the daemon is doing; empty from a daemon that does not say.
        #[serde(default)]
        activity: String,
        /// Optional features this daemon answers, such as [`KIND_FILTER`].
        #[serde(default)]
        capabilities: Vec<String>,
        /// Files whose content is still waiting to be read.
        #[serde(default)]
        pending_content: u64,
        /// Documents in the content index.
        #[serde(default)]
        content_docs: u64,
        /// Bytes the name index takes on disk.
        #[serde(default)]
        name_index_bytes: u64,
        /// Bytes the content index takes on disk.
        #[serde(default)]
        content_index_bytes: u64,
        /// Folders the daemon could not watch.
        #[serde(default)]
        unwatched_dirs: u64,
        /// The daemon's own version; empty from one that does not say.
        #[serde(default)]
        version: String,
    },
    /// The answer to [`RequestBody::Origin`].
    Origin {
        v: u32,
        /// The file's origin; `None` when none is recorded.
        origin: Option<OriginProvenance>,
    },
    /// A command that returns nothing was carried out; `pause`, `resume`,
    /// `rescan`, `rebuild` and `reindex` were queued for the watcher, which
    /// carries them out after this reply. A pause that reaches it first puts
    /// off a queued rescan or rebuild until `resume`.
    Ok { v: u32 },
    /// The daemon refused the request; the client returns
    /// [`ClientError::Daemon`].
    Error {
        v: u32,
        #[serde(default)]
        code: ErrorCode,
        /// Why, in the daemon's words.
        message: String,
    },
    /// The answer to [`RequestBody::Sources`].
    Sources {
        v: u32,
        /// Every catalogued directory.
        roots: Vec<IndexedRoot>,
    },
    /// The answer to [`RequestBody::Versions`].
    Versions {
        v: u32,
        /// The versions kept, newest first.
        versions: Vec<FileVersion>,
        /// Why this machine keeps no versions, when it keeps none: a word of
        /// [`Unavailable::as_str`]. Empty when it does.
        #[serde(default)]
        unavailable: String,
        /// The disk got too full, so new versions are not being kept. A
        /// different sentence from "there are none".
        #[serde(default)]
        paused_for_space: bool,
    },
}

/// Why the daemon refused a request, for a client that says it in its own words.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// It speaks another version of the protocol.
    UnsupportedVersion,
    /// It does not know the command, or a field has a value it does not take.
    BadRequest,
    /// Too many connections are open: a later try may be answered.
    Busy,
    /// Indexing is paused, and the command would index.
    Paused,
    /// The path is in no searched folder, is relative or holds `..`.
    OutsideSources,
    /// It could not do what was asked, for the reason the message gives. Also
    /// what a code this client does not know, or none, reads as.
    #[default]
    #[serde(other)]
    Failed,
}

/// Why a machine keeps no earlier versions of documents, when it keeps none.
///
/// An enum shared by daemon and clients so a new reason is a compile error in
/// every screen that explains it, not a silent catch-all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The person turned it off.
    Disabled,
    /// The filesystem cannot share blocks: ext4, FAT, a network folder.
    NoReflink,
    /// The kernel refuses to share blocks across mount points, which is exactly
    /// what the service has to do: it sees the home folder and its own data
    /// directory as two mounts. Linux allows it from 5.18.
    OldKernel,
    /// A live session: nothing here survives the reboot anyway.
    LiveSession,
    /// A newer build keeps the versions here, in a format this one does not
    /// read: they are left as they are until the program is updated again.
    NewerStore,
    /// The versions kept here cannot be read or written; the daemon's log says
    /// why.
    StoreFailed,
    /// A reason this build has never heard of, from a newer daemon. Not a
    /// catch-all for the screens to hide behind: it is the answer when an old
    /// program is talking to a new service.
    Unknown,
}

impl Unavailable {
    /// The word that travels on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::NoReflink => "no_reflink",
            Self::OldKernel => "old_kernel",
            Self::LiveSession => "live_session",
            Self::NewerStore => "newer_store",
            Self::StoreFailed => "store_failed",
            Self::Unknown => "unknown",
        }
    }

    /// Read the word the daemon sent. An empty string means versions *are* kept.
    #[must_use]
    pub fn from_wire(word: &str) -> Option<Self> {
        match word {
            "" => None,
            "disabled" => Some(Self::Disabled),
            "no_reflink" => Some(Self::NoReflink),
            "old_kernel" => Some(Self::OldKernel),
            "live_session" => Some(Self::LiveSession),
            "newer_store" => Some(Self::NewerStore),
            "store_failed" => Some(Self::StoreFailed),
            _ => Some(Self::Unknown),
        }
    }
}

/// What the daemon knows about one document's earlier versions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionsAnswer {
    /// The versions kept, newest first.
    pub versions: Vec<FileVersion>,
    /// Why nothing is kept on this machine. `None` when versions are kept.
    pub unavailable: Option<Unavailable>,
    /// The disk got too full, so new versions are not being kept.
    pub paused_for_space: bool,
}

/// One directory the daemon catalogues.
///
/// This exists so a file manager can tell "the index has nothing matching here"
/// apart from "the index has never looked here": two states that produce the
/// same empty reply and mean opposite things to the person standing in the
/// folder. Without it a search surface either stays silent about which search it
/// ran, or guesses.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct IndexedRoot {
    /// Absolute path of the catalogued directory. Everything below it is
    /// covered, minus whatever the daemon's ignore rules skip.
    pub path: String,
    /// Display name for the source/device, for a surface that names it.
    #[serde(default)]
    pub name: String,
    /// Whether the text inside files under this root is indexed too. `false`
    /// means only names are, so a search for words inside a document has to
    /// read the files instead of asking here.
    #[serde(default)]
    pub content: bool,
    /// Whether the directory is mounted and readable right now. A retained
    /// catalogue for an unplugged disk answers queries but the files cannot be
    /// opened.
    #[serde(default)]
    pub available: bool,
}

/// Index daemon status: catalog size plus current background activity.
#[derive(Clone, Debug)]
pub struct Status {
    /// Entries in the catalogue: files and folders.
    pub indexed: u64,
    /// Indexing is paused; queries still answer.
    pub paused: bool,
    /// What the daemon is doing, in its own words; `paused` or `indexing`
    /// from a daemon that does not say.
    pub activity: String,
    /// Optional features this daemon answers, such as [`KIND_FILTER`]: a
    /// request field it does not list is ignored by it.
    pub capabilities: Vec<String>,
    /// Files whose content extraction is still deferred: changed recently, or
    /// held busy by another program.
    pub pending_content: u64,
    /// Live document count in the content index.
    pub content_docs: u64,
    /// On-disk size of the name index directory, in bytes.
    pub name_index_bytes: u64,
    /// On-disk size of the content index directory, in bytes.
    pub content_index_bytes: u64,
    /// Folders the daemon could not watch, usually for the inotify watch
    /// limit: changes in them are seen only by the next full reconcile. Zero
    /// from a daemon that does not report it.
    pub unwatched_dirs: u64,
    /// The daemon's own version, as `big-search --version` prints it; empty
    /// from one that does not say.
    pub version: String,
}

/// Errors talking to the daemon.
#[derive(Debug)]
pub enum ClientError {
    /// No daemon listening / socket I/O failure.
    Io(io::Error),
    /// Malformed JSON on the wire.
    Decode(serde_json::Error),
    /// The daemon returned an error reply.
    Daemon {
        code: ErrorCode,
        /// Why, in the daemon's words.
        message: String,
    },
    /// The daemon answered with an unexpected reply kind. A daemon that refuses
    /// the request's protocol version answers with [`ClientError::Daemon`].
    Protocol(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::Io(e) => write!(f, "io: {e}"),
            ClientError::Decode(e) => write!(f, "decode: {e}"),
            ClientError::Daemon { message, .. } => write!(f, "daemon error: {message}"),
            ClientError::Protocol(m) => write!(f, "protocol: {m}"),
        }
    }
}

impl std::error::Error for ClientError {}

impl From<io::Error> for ClientError {
    fn from(e: io::Error) -> Self {
        ClientError::Io(e)
    }
}
impl From<serde_json::Error> for ClientError {
    fn from(e: serde_json::Error) -> Self {
        ClientError::Decode(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_serializes_to_the_wire_shape() {
        let request = Request {
            v: PROTOCOL_VERSION,
            body: RequestBody::Query(QueryRequest {
                q: "rel".into(),
                mode: Mode::Name,
                filter: Filter {
                    ext: vec!["pdf".into()],
                    ..Default::default()
                },
                page: Page {
                    offset: 0,
                    limit: 10,
                },
                include_origin: false,
            }),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"v\":2"));
        assert!(json.contains("\"cmd\":\"query\""));
        assert!(json.contains("\"ext\":[\"pdf\"]"));
    }

    #[test]
    fn reply_roundtrips() {
        let wire = r#"{"kind":"query","v":2,"hits":[{"path":"/a/b.txt","name":"b.txt","score":1.0,"size":5,"mtime":100,"ext":"txt"}],"total":1,"next_offset":null}"#;
        match serde_json::from_str::<Reply>(wire).unwrap() {
            Reply::Query { outcome, .. } => {
                assert_eq!(outcome.total, 1);
                assert_eq!(outcome.hits[0].size, 5);
                assert_eq!(outcome.hits[0].ext, "txt");
                assert_eq!(outcome.content_pending, 0); // additive field defaults
                assert!(!outcome.truncated);
            }
            other => panic!("wrong kind: {other:?}"),
        }

        let status = r#"{"kind":"status","v":2,"indexed":42,"paused":true}"#;
        match serde_json::from_str::<Reply>(status).unwrap() {
            Reply::Status {
                indexed,
                paused,
                activity,
                content_docs,
                name_index_bytes,
                content_index_bytes,
                pending_content,
                ..
            } => {
                assert_eq!(indexed, 42);
                assert!(paused);
                assert!(activity.is_empty());
                assert_eq!(pending_content, 0);
                assert_eq!(content_docs, 0);
                assert_eq!(name_index_bytes, 0);
                assert_eq!(content_index_bytes, 0);
            }
            other => panic!("wrong kind: {other:?}"),
        }

        let status = r#"{"kind":"status","v":2,"indexed":42,"paused":false,"activity":"idle"}"#;
        match serde_json::from_str::<Reply>(status).unwrap() {
            Reply::Status { activity, .. } => assert_eq!(activity, "idle"),
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// A daemon older than the codes sends none, and a later one may send
    /// another.
    #[test]
    fn unknown_error_code_reads_failed() {
        for (code, expected) in [
            ("", ErrorCode::Failed),
            (r#""code":"paused","#, ErrorCode::Paused),
            (r#""code":"from_a_later_daemon","#, ErrorCode::Failed),
        ] {
            let wire = format!(r#"{{"kind":"error","v":2,{code}"message":"m"}}"#);
            match serde_json::from_str::<Reply>(&wire).unwrap() {
                Reply::Error { code, .. } => assert_eq!(code, expected, "{wire}"),
                other => panic!("wrong kind: {other:?}"),
            }
        }
    }

    #[test]
    fn rescan_wire_spelling() {
        let request = Request {
            v: PROTOCOL_VERSION,
            body: RequestBody::Rescan,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"v":2,"cmd":"rescan"}"#
        );
    }

    /// The `sources` command and its reply keep the spelling both ends use.
    ///
    /// A root written by a daemon that only knows the path still reads, and it
    /// reads as "not content-indexed, not available", the cautious pair. The
    /// opposite defaults would have a file manager promise a search it cannot
    /// run and offer files it cannot open.
    #[test]
    fn sources_wire_spelling_round_trips() {
        let request = Request {
            v: PROTOCOL_VERSION,
            body: RequestBody::Sources,
        };
        assert_eq!(
            serde_json::to_string(&request).unwrap(),
            r#"{"v":2,"cmd":"sources"}"#
        );

        let wire = r#"{"kind":"sources","v":2,"roots":[{"path":"/home/p","name":"Home","content":true,"available":true},{"path":"/mnt/backup"}]}"#;
        match serde_json::from_str::<Reply>(wire).unwrap() {
            Reply::Sources { roots, .. } => {
                assert_eq!(
                    roots,
                    [
                        IndexedRoot {
                            path: "/home/p".into(),
                            name: "Home".into(),
                            content: true,
                            available: true,
                        },
                        IndexedRoot {
                            path: "/mnt/backup".into(),
                            name: String::new(),
                            content: false,
                            available: false,
                        },
                    ]
                );
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    /// A hit written before `match_kind` existed still reads, and it reads as a
    /// name match rather than as an unexplained one.
    ///
    /// This is what makes the field free to add: the GUI shows an explanatory
    /// marker only for `Body`, so an old daemon's hits carry no marker at all,
    /// which is right because a `name`-mode query is all they can be.
    #[test]
    fn match_kind_defaults_to_name() {
        let old_hit =
            r#"{"path":"/a/b.txt","name":"b.txt","score":1.0,"size":5,"mtime":100,"ext":"txt"}"#;
        assert_eq!(
            serde_json::from_str::<Hit>(old_hit).unwrap().match_kind,
            MatchKind::Name
        );

        for (wire, expected) in [
            ("name", MatchKind::Name),
            ("body", MatchKind::Body),
            ("both", MatchKind::Both),
        ] {
            let hit = format!(r#"{{"path":"/a/b.txt","name":"b.txt","match_kind":"{wire}"}}"#);
            assert_eq!(
                serde_json::from_str::<Hit>(&hit).unwrap().match_kind,
                expected
            );
        }

        let hit = Hit {
            match_kind: MatchKind::Both,
            ..Hit::default()
        };
        assert!(
            serde_json::to_string(&hit)
                .unwrap()
                .contains(r#""match_kind":"both""#)
        );
    }

    #[test]
    fn origin_fields_are_additive() {
        let old_hit =
            r#"{"path":"/a/b.txt","name":"b.txt","score":1.0,"size":5,"mtime":100,"ext":"txt"}"#;
        let hit: Hit = serde_json::from_str(old_hit).unwrap();
        assert!(hit.origin.is_none());

        let new_hit = r#"{"path":"/a/b.txt","name":"b.txt","origin":{"kind":"app_created","confidence":3,"label":"Criado pelo Editor de Textos","first_seen_at":100}}"#;
        let hit: Hit = serde_json::from_str(new_hit).unwrap();
        assert_eq!(hit.origin.unwrap().kind, "app_created");

        let request: QueryRequest = serde_json::from_str(r#"{"q":"b"}"#).unwrap();
        assert!(!request.include_origin);

        let status = r#"{"kind":"status","v":2,"indexed":42,"paused":false}"#;
        match serde_json::from_str::<Reply>(status).unwrap() {
            Reply::Status {
                capabilities,
                content_docs,
                name_index_bytes,
                content_index_bytes,
                ..
            } => {
                assert!(capabilities.is_empty());
                assert_eq!(content_docs, 0);
                assert_eq!(name_index_bytes, 0);
                assert_eq!(content_index_bytes, 0);
            }
            other => panic!("wrong kind: {other:?}"),
        }
    }

    #[test]
    fn origin_commands_serialize_to_wire_shape() {
        let request = Request {
            v: PROTOCOL_VERSION,
            body: RequestBody::RegisterCopy(PairRequest {
                src: "/from".into(),
                dst: "/to".into(),
                app_id: Some("big-filemanager".into()),
            }),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"v\":2"));
        assert!(json.contains("\"cmd\":\"register_copy\""));
        assert!(json.contains("\"app_id\":\"big-filemanager\""));
    }
}
