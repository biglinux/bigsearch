//! big-search: lean unprivileged search of file names and contents, kept current by watching the disk.
//!
//! `config_cmd` serves `config`; `index_cmd` serves `reindex` and `daemon`.
mod arguments;
mod color;
mod config_cmd;
mod index_cmd;

use arguments::{
    COUNT_OPTIONS, LIST_OPTIONS, SEARCH_OPTIONS, Search, UsageError, no_operands, operands,
    parse_search, path_from_cwd, usage_error,
};
use big_indexd_client::{CANDIDATE_CEILING, Client, ClientError, MAX_QUERY_CHARS, Mode};
use big_search::{
    catalogue, config, content, epoch, extract, index, ipc, mounts, origin, query, scan, settings,
    terminal_text, throttle, watch,
};
use color::{bold, dim, green, print_note, yellow};
use config_cmd::{cmd_config, format_bytes};
use index_cmd::{cmd_daemon, cmd_reindex};

use anyhow::{Context, Result};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::Ordering;
use std::time::Instant;

const USAGE: &str = "\
big-search: fast local search of file names and contents

Usage:
  big-search [--color auto|always|never] <query>
  big-search content <query>           search inside the indexed files
  big-search both <query>              names and contents, without duplicates
  big-search config show               the settings in force
  big-search config preset low-memory  settings for a machine with little memory
  big-search reindex                   rebuild the index of the searched folders
  big-search reindex ROOT...           an index of only these folders, until the
                                       next reindex or service start

Commands:
  count           count catalogued entries; takes --under DIR
  list            list paths; takes --under DIR, -n N and -0
  daemon          the service itself; run it from big-search.service, which starts
                  it again when a disk it indexes comes or goes
  status          what the service is doing
  pause/resume    pause or resume background indexing
  rescan          look for changes made while the service was stopped
  rebuild         read every folder again, with the settings in force
  origin          where a file came from
  versions        the earlier versions kept of a file
  forget-versions forget the versions kept of a file
  capabilities    what the running service offers

Recording origin (for other programs, with the service running):
  register-created PATH [APP_ID]           created by a program
  register-copy SOURCE TARGET [APP_ID]     a copy
  register-move SOURCE TARGET [APP_ID]     moved or renamed
  register-derived SOURCE TARGET [APP_ID]  made from another file

Search:
  -n, --limit N      at most N results
  --under DIR        only inside DIR
  -e, --ext EXT      only this extension; may repeat
  -p, --pages        show matching pages or slides of the visible hits
  --origin           show where each file came from
  -0, --null         paths alone, each ended by a NUL byte, for `xargs -0`
  --                 end of options; the rest is the query, as written
  -h, --help         this text
  -V, --version      print the version

Configuration:
  config show
  config path
  config set KEY VALUE   `big-search config --help` lists the keys
  config preset names-only|low-memory|balanced|complete

Color:
  --color auto|always|never, --no-color. NO_COLOR, CLICOLOR_FORCE and CLICOLOR are honored.

Exit status:
  0 on success, a search with no hits included; 1 on an error; 2 on a command
  line it does not understand.

Examples:
  big-search contract --ext pdf --under ~/Documents
  big-search both goncalves report -n 20 --origin
  big-search config preset names-only && big-search reindex

Hidden files and anything a .gitignore excludes are not indexed. Control and
bidirectional characters in names print as escapes (\\u{1b}).";

fn main() -> ExitCode {
    // SAFETY: called before any thread is spawned.
    unsafe {
        // Rust ignores SIGPIPE, and `big-search x | head` would panic on the
        // closed pipe instead of ending quietly.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        // One malloc arena: the few threads allocate in bursts, and an arena
        // for each raises the peak memory of a reindex with no gain in time.
        #[cfg(target_env = "gnu")]
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("big-search: {error:#}");
            ExitCode::from(if error.is::<UsageError>() { 2 } else { 1 })
        }
    }
}

fn run() -> Result<()> {
    let args = arguments::text_arguments(std::env::args_os().skip(1))?;
    let (choice, args) = arguments::take_color(args)?;
    color::choose(choice);
    let Some((command, rest)) = args.split_first() else {
        color::print_help(USAGE);
        return Ok(());
    };
    if arguments::asks_for_help(&args) {
        color::print_help(if command == "config" {
            config_cmd::USAGE
        } else {
            USAGE
        });
        return Ok(());
    }
    if command == "--version" || command == "-V" {
        println!("big-search {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // Every path starts from it, and no other folder may stand in for it.
    big_search_config::home_dir()?;
    prepare_data_dir();
    match command.as_str() {
        "reindex" => cmd_reindex(rest),
        "count" => cmd_count(rest),
        "list" => cmd_list(rest),
        "config" => cmd_config(rest),
        "daemon" => no_operands(command, rest).and_then(|()| cmd_daemon()),
        "status" => no_operands(command, rest).and_then(|()| cmd_status()),
        "capabilities" => no_operands(command, rest).and_then(|()| cmd_capabilities()),
        "pause" => cmd_control(command, rest, Client::pause),
        "resume" => cmd_control(command, rest, Client::resume),
        "rescan" => cmd_control(command, rest, Client::rescan),
        "rebuild" => cmd_control(command, rest, Client::rebuild),
        "origin" => cmd_origin(rest),
        "versions" => cmd_versions(rest),
        "forget-versions" => cmd_forget_versions(rest),
        "register-created" => cmd_register_created(rest),
        "register-copy" => cmd_register_pair(command, rest, Client::register_copy),
        "register-move" => cmd_register_pair(command, rest, Client::register_move),
        "register-derived" => cmd_register_pair(command, rest, Client::register_derived),
        "content" => cmd_search(rest, Mode::Content),
        "both" => cmd_search(rest, Mode::Both),
        _ => cmd_search(&args, Mode::Name),
    }
}

/// Settles the log, the data folder's privacy and where SQLite spills.
fn prepare_data_dir() {
    // tantivy logs every segment it maps at info.
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,tantivy=warn"),
    )
    .init();

    // Every command may write the data folder, and the shell's umask would
    // leave it readable by other accounts. The daemon refuses to start on this
    // error; elsewhere a warning is enough.
    if let Err(error) = config::ensure_private_data_dir() {
        log::warn!("data directory {}: {error}", config::data_dir().display());
    }

    // The unit's sandbox makes every folder SQLite would spill to read-only,
    // which fails a large scan with SQLITE_IOERR_GETTEMPPATH.
    // SAFETY: called before any thread is spawned; the logger starts none.
    unsafe {
        std::env::set_var("SQLITE_TMPDIR", config::data_dir());
    }
}

/// `count`: how many entries are catalogued, in all or under a folder.
fn cmd_count(tokens: &[String]) -> Result<()> {
    let search = parse_listing("count", tokens, COUNT_OPTIONS)?;
    let reader = index::fixed_reader(&index::open_read_only(&config::index_dir())?)?;
    let count = match search.under.as_deref() {
        None => query::count(&reader),
        Some(dir) => query::list_paths(&reader, usize::MAX, Some(dir))?.len() as u64,
    };
    println!("{count}");
    Ok(())
}

/// `list`: every catalogued path, sorted, with or without the service.
fn cmd_list(tokens: &[String]) -> Result<()> {
    let search = parse_listing("list", tokens, LIST_OPTIONS)?;
    let reader = index::fixed_reader(&index::open_read_only(&config::index_dir())?)?;
    let limit = search.limit.unwrap_or(usize::MAX);
    let paths = query::list_paths(&reader, limit, search.under.as_deref())?;
    print_paths(paths.iter().map(String::as_str), search.null)
}

/// Print each path on a line for a person, or as it is before a NUL, which no
/// path holds, for another program.
fn print_paths<'a>(paths: impl Iterator<Item = &'a str>, null: bool) -> Result<()> {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for path in paths {
        if null {
            out.write_all(path.as_bytes())?;
            out.write_all(b"\0")?;
        } else {
            writeln!(out, "{}", terminal_text(path))?;
        }
    }
    Ok(out.flush()?)
}

/// The options of `count` and `list`, which search for no words.
fn parse_listing(command: &str, tokens: &[String], accepted: &[&str]) -> Result<Search> {
    let search = parse_search(tokens, accepted)?;
    if search.query.is_empty() {
        return Ok(search);
    }
    Err(usage_error(format!(
        "`big-search {command}` takes no words; `big-search -- {command} {}` searches for them",
        search.query
    )))
}

/// A client pointed at this session's daemon socket.
///
/// Refuses when the session has no runtime directory rather than falling back to
/// `/tmp`: that directory is world-writable, so another local account could put
/// a socket there first and answer in the daemon's place.
fn daemon_client() -> Result<Client> {
    let socket = config::socket_path()
        .context("this session has no XDG_RUNTIME_DIR, so there is no daemon socket")?;
    Ok(Client::new(socket))
}

/// What to tell the person when the daemon did not do what a command asked.
fn daemon_error(error: ClientError) -> anyhow::Error {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    match error {
        ClientError::Io(error) if matches!(error.kind(), NotFound | ConnectionRefused) => {
            anyhow::anyhow!(
                "no big-search daemon running (start it: systemctl --user start big-search)"
            )
        }
        ClientError::Io(error) => {
            anyhow::Error::new(error).context("the big-search daemon did not answer")
        }
        other => anyhow::Error::new(other),
    }
}

/// `status`: ask the running daemon for its cataloged count and paused state.
fn cmd_status() -> Result<()> {
    let status = daemon_client()?.status().map_err(daemon_error)?;
    println!(
        "{} {} · {}",
        bold("indexed"),
        status.indexed,
        status.activity
    );
    if status.version != env!("CARGO_PKG_VERSION") {
        let running = if status.version.is_empty() {
            "an older version".to_string()
        } else {
            format!("version {}", terminal_text(&status.version))
        };
        println!(
            "{}",
            yellow(&format!(
                "the running service is {running} and this command is {}; `systemctl --user restart big-search` runs the installed one",
                env!("CARGO_PKG_VERSION")
            ))
        );
    }
    if status.activity == "failed" {
        println!(
            "{}",
            yellow(
                "indexing failed and is tried again within 5 minutes; `systemctl --user restart big-search` tries now"
            )
        );
    }
    println!(
        "{} {} documents · {} {} (names {} + content {})",
        bold("content:"),
        status.content_docs,
        dim("indexes:"),
        format_bytes(
            status
                .name_index_bytes
                .saturating_add(status.content_index_bytes)
        ),
        format_bytes(status.name_index_bytes),
        format_bytes(status.content_index_bytes)
    );
    if status.pending_content > 0 {
        println!(
            "{}",
            yellow(&format!(
                "content pending: {} file(s) recently edited or busy in another program",
                status.pending_content
            ))
        );
    }
    if status.unwatched_dirs > 0 {
        println!(
            "{}",
            yellow(&format!(
                "{} folder(s) not watched for changes (probably the fs.inotify.max_user_watches limit)",
                status.unwatched_dirs
            ))
        );
    }
    Ok(())
}

fn cmd_capabilities() -> Result<()> {
    let status = daemon_client()?.status().map_err(daemon_error)?;
    for capability in status.capabilities {
        println!("{capability}");
    }
    Ok(())
}

fn cmd_origin(tokens: &[String]) -> Result<()> {
    let path = one_path("origin", tokens)?;
    let asked = path_from_cwd(path);
    let origin = match daemon_client()?.origin(&asked) {
        Ok(origin) => origin,
        Err(ClientError::Io(_)) => {
            origin::OriginReader::new(config::origin_db_path()).origin(Path::new(&asked))?
        }
        Err(error) => return Err(daemon_error(error)),
    };
    print_origin(path, origin.as_ref());
    Ok(())
}

/// `versions PATH`: the earlier versions kept of a file.
fn cmd_versions(tokens: &[String]) -> Result<()> {
    let path = one_path("versions", tokens)?;
    let answer = daemon_client()?
        .versions(&path_from_cwd(path))
        .map_err(daemon_error)?;
    let path = terminal_text(path);
    if let Some(reason) = answer.unavailable {
        println!("{path}: {}", dim(explain_unavailable(reason)));
        return Ok(());
    }
    if answer.paused_for_space {
        println!("{}", dim("low on free space: new versions are paused"));
    }
    if answer.versions.is_empty() {
        println!("{path}: {}", dim("no versions kept"));
        return Ok(());
    }
    println!("{path}");
    for version in answer.versions {
        println!(
            "  {:>16}  {:>10}  {:<14}  {}",
            how_long_ago(version.saved_at),
            format_bytes(version.size),
            terminal_text(&version.reason),
            terminal_text(&version.object)
        );
    }
    Ok(())
}

fn cmd_forget_versions(tokens: &[String]) -> Result<()> {
    let path = one_path("forget-versions", tokens)?;
    daemon_client()?
        .forget_versions(&path_from_cwd(path))
        .map_err(daemon_error)?;
    println!("{} {}", green("forgotten"), terminal_text(path));
    Ok(())
}

/// Why this machine keeps no versions, in the words the interface uses.
fn explain_unavailable(reason: big_indexd_client::Unavailable) -> &'static str {
    use big_indexd_client::Unavailable;

    match reason {
        Unavailable::Disabled => "file history is off",
        Unavailable::NoReflink => "this disk keeps no earlier versions",
        Unavailable::OldKernel => "this system's kernel is too old to keep versions",
        Unavailable::LiveSession => "a live session keeps nothing",
        Unavailable::NewerStore => {
            "a newer version of big-search keeps the versions here; update it to see them"
        }
        Unavailable::StoreFailed => "the versions kept cannot be read; the service's log says why",
        Unavailable::Unknown => "this service keeps no versions here",
    }
}

/// How long ago, in words: this binary has no time zone database to write a
/// local date with.
fn how_long_ago(saved_at: i64) -> String {
    let seconds = (epoch::now_secs() - saved_at).max(0);
    match seconds {
        0..=90 => "just now".to_string(),
        91..=5399 => format!("{} min ago", seconds / 60),
        5400..=86_399 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

fn one_path<'a>(command: &str, tokens: &'a [String]) -> Result<&'a str> {
    match operands(tokens)?.as_slice() {
        [path] => Ok(path),
        _ => Err(usage_error(format!("usage: big-search {command} PATH"))),
    }
}

fn cmd_register_created(tokens: &[String]) -> Result<()> {
    let (path, app_id) = match operands(tokens)?.as_slice() {
        [path] => (path_from_cwd(path), None),
        [path, app_id] => (path_from_cwd(path), Some(*app_id)),
        _ => {
            return Err(usage_error(
                "usage: big-search register-created PATH [APP_ID]",
            ));
        }
    };
    daemon_client()?
        .register_created(&path, app_id)
        .map_err(daemon_error)?;
    println!("ok");
    Ok(())
}

fn cmd_register_pair(
    command: &str,
    tokens: &[String],
    register: fn(&Client, &str, &str, Option<&str>) -> Result<(), ClientError>,
) -> Result<()> {
    let (source, target, app_id) = match operands(tokens)?.as_slice() {
        [source, target] => (path_from_cwd(source), path_from_cwd(target), None),
        [source, target, app_id] => (path_from_cwd(source), path_from_cwd(target), Some(*app_id)),
        _ => {
            return Err(usage_error(format!(
                "usage: big-search {command} SOURCE TARGET [APP_ID]"
            )));
        }
    };
    register(&daemon_client()?, &source, &target, app_id).map_err(daemon_error)?;
    println!("ok");
    Ok(())
}

fn print_origin(path: &str, origin: Option<&big_indexd_client::OriginProvenance>) {
    // Every field but the numbers comes from file names, extended attributes or
    // other programs' databases.
    let Some(origin) = origin else {
        println!("{}: no origin", terminal_text(path));
        return;
    };
    println!("{}", terminal_text(path));
    println!("kind: {}", terminal_text(&origin.kind));
    println!("confidence: {}", origin.confidence);
    println!("label: {}", terminal_text(&origin.label));
    println!("first_seen_at: {}", origin.first_seen_at);
    for (field, value) in [
        ("source_app", &origin.source_app),
        ("source_path", &origin.source_path),
        ("source_device_id", &origin.source_device_id),
        ("source_device_label", &origin.source_device_label),
        ("source_domain", &origin.source_domain),
    ] {
        if let Some(value) = value {
            println!("{field}: {}", terminal_text(value));
        }
    }
}

/// Sends `pause`, `resume`, `rescan` or `rebuild`, which the daemon answers at
/// once and carries out in the background.
fn cmd_control(
    command: &str,
    tokens: &[String],
    ask: fn(&Client) -> Result<(), ClientError>,
) -> Result<()> {
    no_operands(command, tokens)?;
    ask(&daemon_client()?).map_err(daemon_error)?;
    println!("{command}: ok");
    Ok(())
}

/// Cap on how many results we re-extract for `-p` page numbers (pdftotext per file).
const PAGES_SCAN_CAP: usize = 200;

fn cmd_search(tokens: &[String], mode: Mode) -> Result<()> {
    let s = parse_search(tokens, SEARCH_OPTIONS)?;
    if s.query.is_empty() {
        return Err(usage_error("no words to search for"));
    }
    // Filters and paging are resolved server-side.
    let filter = query::Filter {
        under: s.under.clone(),
        ext: s.ext.clone(),
        ..Default::default()
    };
    let page = query::Page {
        offset: 0,
        limit: s.limit.unwrap_or(CANDIDATE_CEILING),
    };

    // Prefer the warm daemon; open the index read-only when none is listening,
    // as in a session without a runtime directory (cron, `su`).
    let client = config::socket_path().map(Client::new);
    let daemon_query = client.as_ref().map(|client| {
        let outcome = if s.include_origin {
            client.query_with_origin(&s.query, mode, filter.clone(), page.clone())
        } else {
            client.query(&s.query, mode, filter.clone(), page.clone())
        };
        (client, outcome)
    });
    // A running daemon searches with the profile it started with, which may
    // differ from the configuration on disk now.
    let (outcome, content_on) = match daemon_query {
        Some((client, Ok(outcome))) => {
            // A status that fails after the query answered leaves the note out.
            let content_on = mode == Mode::Name
                || !client.status().is_ok_and(|status| {
                    status
                        .capabilities
                        .iter()
                        .any(|c| c == big_indexd_client::NAMES_ONLY)
                });
            (outcome, content_on)
        }
        None | Some((_, Err(ClientError::Io(_)))) => (
            query_without_daemon(&s, mode, &filter, &page)?,
            settings::content_index_enabled(),
        ),
        Some((_, Err(error))) => return Err(daemon_error(error)),
    };

    if s.null {
        print_paths(outcome.hits.iter().map(|hit| hit.path.as_str()), true)?;
    } else {
        print_hits(&s, &outcome);
    }
    print_search_notes(&s.query, &outcome, mode != Mode::Name && !content_on);
    Ok(())
}

/// What a search left out, on stderr: words past the query's limit, content
/// search off in this profile, matches past the candidate ceiling, files not yet
/// extracted.
fn print_search_notes(words: &str, outcome: &big_indexd_client::QueryOutcome, content_off: bool) {
    if words.chars().nth(MAX_QUERY_CHARS).is_some() {
        print_note(&format!(
            "only the words in the first {MAX_QUERY_CHARS} characters were searched for"
        ));
    }
    if content_off {
        print_note(
            "the settings leave contents unread; `big-search config preset balanced` reads them",
        );
    }
    if outcome.truncated {
        print_note(&format!(
            "the search read only the first {CANDIDATE_CEILING} matches, so some may be missing; add words to narrow it"
        ));
    }
    // "Loading" hint: files recently edited or busy in another program are not
    // extracted yet (this very search already told the daemon to try them now).
    if outcome.content_pending > 0 {
        print_note(&format!(
            "the content of {} file(s) recently edited or busy in another program is not indexed yet; search again in a moment",
            outcome.content_pending
        ));
    }
}

/// The same query against the index files, read-only, when no daemon listens.
fn query_without_daemon(
    s: &Search,
    mode: Mode,
    filter: &query::Filter,
    page: &query::Page,
) -> Result<big_indexd_client::QueryOutcome> {
    let index = index::open_for_queries(&config::index_dir())?;
    let content_index = matches!(mode, Mode::Content | Mode::Both)
        .then(|| index::open_for_queries(&config::content_index_dir()))
        .transpose()?;
    let origin_reader = s
        .include_origin
        .then(|| origin::OriginReader::new(config::origin_db_path()));
    let name_reader = index::query_reader(&index)?;
    let content_reader = content_index
        .as_ref()
        .map(index::query_reader)
        .transpose()?;
    let catalogue = catalogue::CatalogueReader::new(&config::state_db_path());
    query::run_query(
        query::QueryIndexes {
            name: &name_reader,
            content: content_reader.as_ref(),
            catalogue: &catalogue,
        },
        &s.query,
        mode,
        filter,
        page,
        s.include_origin,
        origin_reader.as_ref(),
    )
}

fn print_hits(s: &Search, outcome: &big_indexd_client::QueryOutcome) {
    let terms: Vec<String> = s.query.split_whitespace().map(String::from).collect();
    for (i, h) in outcome.hits.iter().enumerate() {
        // `-p`: annotate paginated formats with the page/slide numbers that match.
        if s.pages && i < PAGES_SCAN_CAP {
            let pp = extract::pages_with(std::path::Path::new(&h.path), &terms);
            if !pp.is_empty() {
                let list: Vec<String> = pp.iter().map(usize::to_string).collect();
                println!("{}  (p. {})", terminal_text(&h.path), list.join(", "));
                continue;
            }
        }
        // A hit on an offline removable/network source: still listed, flagged with
        // the device it lives on.
        if !h.available {
            let location = if h.source.is_empty() {
                "offline".to_string()
            } else {
                format!("offline · on {}", h.source)
            };
            println!("{}", format_hit_path(h, Some(&location), s.include_origin));
        } else {
            println!("{}", format_hit_path(h, None, s.include_origin));
        }
    }
}

fn format_hit_path(
    hit: &big_indexd_client::Hit,
    location: Option<&str>,
    include_origin: bool,
) -> String {
    let mut notes = Vec::new();
    if let Some(location) = location {
        notes.push(location.to_string());
    }
    if include_origin && let Some(origin) = &hit.origin {
        notes.push(format!("origin: {}", origin.label));
    }
    let path = terminal_text(&hit.path);
    if notes.is_empty() {
        path.into_owned()
    } else {
        let notes = terminal_text(&notes.join("; ")).into_owned();
        format!("{path}  {}", dim(&format!("[{notes}]")))
    }
}
