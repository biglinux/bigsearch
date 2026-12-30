//! Client and wire types of the `big-indexd` protocol, which the big-search daemon
//! speaks on a Unix socket.
//!
//! `serde` and `std` only, so a graphical program never links the index engine. The
//! daemon uses these same types, and the crate's `README.md` states the contract of the
//! socket.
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

/// The protocol version this client speaks.
pub const PROTOCOL_VERSION: u32 = 2;

/// The most candidates the daemon reads for one query, before filtering and paging.
///
/// Where [`QueryOutcome::total`] is capped at it, a total equal to it means "at least
/// this many", and must not be shown as an exact count. A `list` or `largest` page is
/// also at most this long.
pub const CANDIDATE_CEILING: usize = 5_000;

/// The most characters of [`QueryRequest::q`] the daemon searches for. It stops at the
/// last whole word within them, so a longer text finds at least what the whole of it
/// would.
pub const MAX_QUERY_CHARS: usize = 256;

/// The origin of a hit, sent when [`QueryRequest::include_origin`] asks for it.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq, Eq)]
pub struct OriginSummary {
    pub kind: String,
    pub confidence: u8,
    pub label: String,
    pub first_seen_at: i64,
}

/// Where one file came from.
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

/// Which index a hit was found through, so a client can explain one whose name does not
/// hold the query.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// The file name. The default, so a hit that does not say reads as a name match.
    #[default]
    Name,
    /// The content index alone, which holds the text of the file, its metadata and its
    /// tags.
    Body,
    /// The name and the content.
    Both,
    /// One this client does not know, from a newer daemon.
    #[serde(other)]
    Unknown,
}

/// One search result, with the metadata a client would otherwise read from the disk.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Hit {
    /// Absolute path of the file.
    pub path: String,
    /// The file name, without its folder.
    pub name: String,
    #[serde(default)]
    pub score: f32,
    /// Which index found it; [`MatchKind::Name`] from a daemon that does not say.
    #[serde(default)]
    pub match_kind: MatchKind,
    /// Size in bytes; 0 when unknown.
    #[serde(default)]
    pub size: u64,
    /// Modification time in seconds since 1970; 0 when unknown.
    #[serde(default)]
    pub mtime: i64,
    /// Lowercase extension without the dot; empty for none.
    #[serde(default)]
    pub ext: String,
    /// Media type (`video/mp4`), from the name or, when the name cannot tell, the first
    /// bytes; empty when unknown or from a daemon that does not say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mime: String,
    /// Display name of the source the file is in; empty for none.
    #[serde(default)]
    pub source: String,
    /// Whether the file can be reached right now. `false` means that it is on a
    /// removable or network source that is away, which `source` names; `size` and
    /// `mtime` are then 0.
    #[serde(default)]
    pub available: bool,
    /// The file's origin, when the query asked for it and one is recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<OriginSummary>,
}

/// What the daemon keeps of the results: a hit passes every field that is set.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Filter {
    /// Only paths inside this folder, at any depth; the folder itself is not
    /// inside it. `/` holds everything.
    #[serde(default)]
    pub under: Option<String>,
    /// Only these extensions, lowercase without the dot; empty for any.
    #[serde(default)]
    pub ext: Vec<String>,
    /// Only these media types (`application/pdf`) or groups (`image/*`); empty for any.
    /// For daemons with the [`MIME_FILTER`] capability.
    #[serde(default)]
    pub mime: Vec<String>,
    /// Only modification times in `[from, to]`, both included, in seconds since 1970.
    #[serde(default)]
    pub mtime: Option<[i64; 2]>,
    /// Only sizes in `[from, to]`, both included, in bytes.
    #[serde(default)]
    pub size: Option<[u64; 2]>,
    /// Only folders, or only the rest. For daemons with the [`KIND_FILTER`] capability:
    /// any other ignores it and answers both. `None` is left out of the request.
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

/// The window of results a query asks for.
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

/// One page of results.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct QueryOutcome {
    /// The results on this page, at most [`Page::limit`] of them.
    pub hits: Vec<Hit>,
    /// Matches after filtering.
    ///
    /// In the `name`, `content` and `both` modes it is capped at [`CANDIDATE_CEILING`]:
    /// equal to it, it means "at least this many". In the `name` and `content` modes
    /// without date or size filters the daemon reads only the candidates a page needs
    /// and counts the rest from the index, so a total can run over what paging reaches:
    /// the last `next_offset` may return fewer hits than asked for, or none.
    ///
    /// In the `list` and `largest` modes without a `mime` or `kind` filter it is exact,
    /// and may exceed the ceiling: hits come newest (`list`) or largest (`largest`)
    /// first, and paging by `next_offset` reaches every one. With a `mime` or `kind`
    /// filter, both modes are unordered and capped like the others.
    ///
    /// Files deleted since they were indexed are counted in every mode, so a page can
    /// hold fewer hits than asked for while `next_offset` still advances by the full
    /// page.
    pub total: usize,
    /// The offset to ask for next; `None` at the end.
    pub next_offset: Option<usize>,
    /// About how many files have text still to be read, in the `content` and `both`
    /// modes: with any, matches may be missing. The query itself asks for them to be
    /// read at once, the ones just edited too.
    #[serde(default)]
    pub content_pending: u64,
    /// The search stopped at [`CANDIDATE_CEILING`] candidates before the folder,
    /// extension, type, date and size filters ran: matches past them were never read,
    /// so this page can miss some and `total` is a floor. A narrower query reaches
    /// them; paging does not.
    #[serde(default)]
    pub truncated: bool,
}

/// One request: a command and the protocol version it is written in.
#[derive(Serialize, Deserialize, Debug)]
pub struct Request {
    pub v: u32,
    #[serde(flatten)]
    pub body: RequestBody,
}

/// One command and its fields. On the wire, `cmd` is the variant's name in snake case.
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
    /// How big the indexes are and what the daemon is doing.
    Status,
    /// Stop indexing; queries keep answering from the current index.
    Pause,
    /// Index again, catching up on what changed while paused.
    Resume,
    /// Reconcile the sources with the catalogue. Refused while indexing is paused.
    Rescan,
    /// Read every source from the start. Refused while indexing is paused.
    Rebuild,
    /// Index one path again although neither its size nor its modification time
    /// changed, as after an edit of its tags, which are an extended attribute.
    Reindex(PathRequest),
    /// The folders this daemon indexes, each an [`IndexedRoot`].
    Sources,
    /// Forget every recorded origin. The daemon holds the database open, so a client
    /// that deletes the file instead loses what is recorded next.
    ClearOrigin,
    /// The earlier versions kept for one document.
    Versions(PathRequest),
    /// Keep the current state of a document, so that restoring a version over it can be
    /// undone.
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
    /// `saved`, or `before_restore` for the state a restore was about to overwrite.
    pub reason: String,
    /// The file this version can be read from. A client must not write to it.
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

/// One reply, told apart by `kind`. Each carries `v`, the protocol version the daemon
/// speaks.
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
    /// The command was carried out. `pause`, `resume`, `rescan`, `rebuild` and
    /// `reindex` were only queued, and are carried out after this reply: a pause that
    /// reaches the queue first puts off a rescan or rebuild until `resume`.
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
        /// Every folder the daemon indexes.
        roots: Vec<IndexedRoot>,
    },
    /// The answer to [`RequestBody::Versions`].
    Versions {
        v: u32,
        /// The versions kept, newest first.
        versions: Vec<FileVersion>,
        /// Why none is kept of this document, a word of [`Unavailable::as_str`]; empty
        /// when they are kept, and beside any version.
        #[serde(default)]
        unavailable: String,
        /// The disk is too full, so new versions are not kept.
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

/// Why no earlier versions of a document are kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unavailable {
    /// The person turned it off.
    Disabled,
    /// The filesystem cannot share blocks (ext4, FAT, a network folder), or is another
    /// than the one that holds the versions.
    NoReflink,
    /// The kernel does not share blocks across mount points, as Linux does from 5.18:
    /// the service sees the home folder and its own data folder as two mounts.
    OldKernel,
    /// A live session, where nothing outlives the reboot.
    LiveSession,
    /// The versions here are in the format of a newer daemon, and stay as they are
    /// until the program is updated.
    NewerStore,
    /// The versions kept here cannot be read or written; the daemon's log says why.
    StoreFailed,
    /// A reason this client does not know, from a newer daemon.
    Unknown,
}

impl Unavailable {
    /// The word on the wire.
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

    /// Reads the word the daemon sent; `None` for an empty one, which means that
    /// versions are kept.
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
    /// Why none is kept. `None` when they are kept, and beside any version.
    pub unavailable: Option<Unavailable>,
    /// The disk is too full, so new versions are not kept.
    pub paused_for_space: bool,
}

/// One folder the daemon indexes. It lets a client tell "nothing here matches" from
/// "this folder is not searched", which a query answers alike.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct IndexedRoot {
    /// Absolute path of the folder. Everything below it is covered, except what the
    /// daemon's ignore rules skip.
    pub path: String,
    /// Display name of the source.
    #[serde(default)]
    pub name: String,
    /// Whether the text inside its files is indexed too. With `false` only names are,
    /// and a search for words inside a document has to read the files.
    #[serde(default)]
    pub content: bool,
    /// Whether the folder can be read right now. A disk that is away still answers
    /// queries, but its files cannot be opened.
    #[serde(default)]
    pub available: bool,
}

/// What the daemon holds and is doing.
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
    /// About how many files have text still to be read: not reached yet, just
    /// edited, or held busy by another program.
    pub pending_content: u64,
    /// Documents in the content index.
    pub content_docs: u64,
    /// Bytes the name index takes on disk.
    pub name_index_bytes: u64,
    /// Bytes the content index takes on disk.
    pub content_index_bytes: u64,
    /// Folders the daemon could not watch, usually for the inotify watch limit: changes
    /// in them are seen only by the next full reconcile. Zero from a daemon that does
    /// not say.
    pub unwatched_dirs: u64,
    /// The daemon's own version, as `big-search --version` prints it; empty
    /// from one that does not say.
    pub version: String,
}

/// Why a call to the daemon failed.
#[derive(Debug)]
pub enum ClientError {
    /// No daemon is listening, or the socket failed or timed out.
    Io(io::Error),
    /// The reply does not decode: malformed JSON, or a kind this client does not know.
    Decode(serde_json::Error),
    /// The daemon refused the request.
    Daemon {
        code: ErrorCode,
        /// Why, in the daemon's words.
        message: String,
    },
    /// The daemon answered with the reply of another command. One that refuses the
    /// request's protocol version answers with [`ClientError::Daemon`].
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
                assert_eq!(outcome.content_pending, 0);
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

    /// An older daemon sends no code, and a later one may send another.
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

    /// A root that names only its path reads as neither content-indexed nor available:
    /// the opposite would promise a search the daemon cannot run and files nobody can
    /// open.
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
            ("from_a_later_daemon", MatchKind::Unknown),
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
