//! What the daemon tests share: starting the built daemon in a private home,
//! talking to it over its socket and reading its state database.
#![allow(
    dead_code,
    reason = "every test binary compiles this module; each uses part of it"
)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

use super::scratch;

pub struct KillOnDrop(pub Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn env_cmd(args: &[&str], home: &Path, xdg_storage_home: &Path, run: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_big-search"));
    c.args(args)
        .env("RUST_LOG", "off")
        .env("HOME", home)
        .env("XDG_DATA_HOME", xdg_storage_home)
        .env("XDG_CONFIG_HOME", xdg_storage_home.join("cfg"))
        .env("XDG_RUNTIME_DIR", run)
        .env("BIG_SEARCH_KEEP_PRIORITY", "1");
    c
}

/// Send one request line and return the reply. A daemon that stops answering fails
/// the test instead of hanging it.
pub fn send_daemon_request(sock: &Path, json: &str) -> String {
    let mut stream = UnixStream::connect(sock).expect("connect daemon");
    let limit = Some(Duration::from_secs(30));
    stream.set_read_timeout(limit).unwrap();
    stream.set_write_timeout(limit).unwrap();
    stream.write_all(json.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut line = String::new();
    BufReader::new(&stream)
        .read_line(&mut line)
        .unwrap_or_else(|error| panic!("no reply to {json}: {error}"));
    line
}

/// Whether the daemon bound `sock`, given the time a busy disk may take.
pub fn wait_socket(sock: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if sock.exists() {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

pub fn await_content_result(
    home: &Path,
    xdg_storage_home: &Path,
    run: &Path,
    query: &str,
    needle: &str,
) -> bool {
    // Covers one 30 s rest of the backfill on a busy machine, which a parallel
    // build is enough to cause.
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        let output = env_cmd(&["content", "--", query], home, xdg_storage_home, run)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "content query failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if String::from_utf8_lossy(&output.stdout).contains(needle) {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    false
}

pub fn command_accepted(sock: &Path, cmd: &str) -> bool {
    send_daemon_request(sock, &format!("{{\"v\":2,\"cmd\":\"{cmd}\"}}")).contains("\"kind\":\"ok\"")
}

pub fn indexed_count(sock: &Path) -> Option<u64> {
    let reply = send_daemon_request(sock, "{\"v\":2,\"cmd\":\"status\"}");
    let rest = &reply[reply.find("\"indexed\":")? + "\"indexed\":".len()..];
    rest[..rest.find(|c: char| !c.is_ascii_digit())?]
        .parse()
        .ok()
}

/// Whether `indexed` reaches `want`: a rebuild walks the disk in the background,
/// slowly on a busy machine.
pub fn await_indexed(sock: &Path, want: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(45);
    while Instant::now() < deadline {
        if indexed_count(sock) == Some(want) {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

pub fn await_paused(sock: &Path, want: bool) -> bool {
    let needle = format!("\"paused\":{want}");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if send_daemon_request(sock, "{\"v\":2,\"cmd\":\"status\"}").contains(&needle) {
            return true;
        }
        sleep(Duration::from_millis(50));
    }
    false
}

/// One `query` over the socket: its `total` and the paths of its hits. `total` also
/// counts what the index holds for a file that is gone; the hits do not.
pub fn query_paths(sock: &Path, mode: &str, q: &str, under: &Path) -> (u64, Vec<String>) {
    let request = serde_json::json!({
        "v": 2, "cmd": "query", "q": q, "mode": mode,
        "filter": { "under": under }, "page": { "limit": 100 },
    });
    let reply: serde_json::Value =
        serde_json::from_str(&send_daemon_request(sock, &request.to_string())).unwrap();
    let paths = reply["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit["path"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    (reply["total"].as_u64().unwrap_or(u64::MAX), paths)
}

pub fn catalogue_rows(xdg_storage_home: &Path, namespace: &str, dir: &Path) -> i64 {
    let db = rusqlite::Connection::open_with_flags(
        xdg_storage_home.join("big-search/state.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let dir = dir.to_str().unwrap();
    db.query_row(
        "SELECT COUNT(*) FROM file_state WHERE namespace = ?1 AND path >= ?2 AND path < ?3",
        rusqlite::params![namespace, format!("{dir}/"), format!("{dir}0")],
        |row| row.get(0),
    )
    .unwrap()
}

/// The inotify watches of a process, as the kernel lists them.
pub fn inotify_watches(pid: u32) -> usize {
    std::fs::read_dir(format!("/proc/{pid}/fdinfo"))
        .unwrap()
        .flatten()
        .filter_map(|entry| std::fs::read_to_string(entry.path()).ok())
        .map(|info| {
            info.lines()
                .filter(|line| line.starts_with("inotify wd:"))
                .count()
        })
        .sum()
}

/// Whether `check` holds within 20 s.
pub fn settles(check: impl Fn() -> bool) -> bool {
    settles_within(Duration::from_secs(20), check)
}

pub fn settles_within(wait: Duration, check: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if check() {
            return true;
        }
        sleep(Duration::from_millis(100));
    }
    false
}

/// A home whose `docs` holds `first.txt` ("alpha"), and the daemon's data and
/// runtime folders.
pub struct Sandbox {
    pub base: scratch::ScratchDir,
    pub home: PathBuf,
    pub docs: PathBuf,
    pub data: PathBuf,
    pub run: PathBuf,
    pub sock: PathBuf,
}

impl Sandbox {
    pub fn new(name: &str) -> Self {
        let base = scratch::scratch_dir(name);
        let home = base.join("home");
        let docs = home.join("docs");
        let run = base.join("run");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(docs.join("first.txt"), "alpha").unwrap();
        Self {
            data: base.join("data"),
            sock: run.join("biglinux/indexd.sock"),
            base,
            home,
            docs,
            run,
        }
    }

    pub fn configure(&self, settings: &str) {
        let folder = self.data.join("cfg/big-search");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("config.toml"), settings).unwrap();
    }

    pub fn command(&self, args: &[&str]) -> Command {
        env_cmd(args, &self.home, &self.data, &self.run)
    }

    /// What the command prints, once it succeeds.
    pub fn stdout_of(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    pub fn reindex(&self) {
        self.stdout_of(&["reindex", self.home.to_str().unwrap()]);
    }

    pub fn start(&self) -> KillOnDrop {
        self.start_with(&[])
    }

    pub fn start_with(&self, env: &[(&str, &str)]) -> KillOnDrop {
        let mut command = self.command(&["daemon"]);
        let daemon = KillOnDrop(command.envs(env.iter().copied()).spawn().unwrap());
        assert!(wait_socket(&self.sock), "daemon never bound socket");
        daemon
    }

    /// Stop the daemon once its run is recorded, as a restart finds it.
    pub fn stop(&self, daemon: KillOnDrop) {
        assert!(
            settles(|| self.run_recorded()),
            "the run never recorded its folders"
        );
        drop(daemon);
        let _ = std::fs::remove_file(&self.sock);
    }

    pub fn state_db(&self) -> rusqlite::Result<rusqlite::Connection> {
        rusqlite::Connection::open_with_flags(
            self.data.join("big-search/state.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
    }

    /// Whether a run recorded its watched folders for the next start.
    pub fn run_recorded(&self) -> bool {
        self.state_db()
            .and_then(|db| {
                db.query_row(
                    "SELECT COUNT(*) FROM meta WHERE key = 'watch_fingerprint'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
            })
            .is_ok_and(|rows| rows == 1)
    }

    pub fn catalogued_size(&self, path: &Path) -> Option<i64> {
        self.state_db()
            .and_then(|db| {
                db.query_row(
                    "SELECT size FROM file_state WHERE namespace = 'name' AND path = ?1",
                    [path.to_str().unwrap()],
                    |row| row.get(0),
                )
            })
            .ok()
    }

    /// A start that watches the saved folders reports indexing until every one is
    /// watched.
    pub fn await_idle(&self) -> bool {
        settles(|| {
            send_daemon_request(&self.sock, "{\"v\":2,\"cmd\":\"status\"}")
                .contains("\"activity\":\"idle\"")
        })
    }

    pub fn name_hits(&self, q: &str) -> u64 {
        query_paths(&self.sock, "name", q, &self.home).0
    }

    /// Wait until a file written in `docs` is found, and so every earlier event was
    /// handled.
    pub fn await_docs_watched(&self) {
        assert!(self.await_idle(), "the start never finished watching");
        std::fs::write(self.docs.join("online.txt"), "gamma").unwrap();
        assert!(
            settles(|| self.name_hits("online") == 1),
            "docs was not watched after the restart"
        );
    }

    /// Folder times are compared in whole seconds, with a second of margin.
    pub fn age_folders(&self) {
        sleep(Duration::from_millis(2100));
    }
}

/// The content side follows a departure in the next backfill pass, which a busy
/// machine delays.
pub const SETTLE: Duration = Duration::from_secs(45);

/// Nothing of the tree that was at `old` is left in any index or catalogue.
pub fn assert_tree_gone(sock: &Path, data: &Path, old: &Path, tree: &str) {
    assert!(
        settles_within(SETTLE, || query_paths(sock, "list", "", old).0 == 0),
        "{tree}: the catalogue still lists {:?}",
        query_paths(sock, "list", "", old)
    );
    assert!(
        settles_within(SETTLE, || query_paths(sock, "name", tree, old).0 == 0),
        "{tree}: the name index still holds {:?}",
        query_paths(sock, "name", tree, old)
    );
    let word = format!("{tree}worddeep");
    assert!(
        settles_within(SETTLE, || query_paths(sock, "content", &word, old).0 == 0),
        "{tree}: the content index still answers for the old path"
    );
    assert!(
        settles_within(SETTLE, || catalogue_rows(data, "content", old) == 0),
        "{tree}: the content catalogue still holds rows under the old path"
    );
    assert_eq!(catalogue_rows(data, "name", old), 0);
}

pub fn ask(sock: &Path, request: &serde_json::Value) -> serde_json::Value {
    serde_json::from_str(&send_daemon_request(sock, &request.to_string())).unwrap()
}

pub fn path_cmd(cmd: &str, path: &Path) -> serde_json::Value {
    serde_json::json!({"v": 2, "cmd": cmd, "path": path})
}

/// Each request must be answered ok for `None`, otherwise refused with a message
/// holding the text given.
pub fn assert_answers(sock: &Path, cells: &[(serde_json::Value, Option<&str>)]) {
    for (request, refusal) in cells {
        let answer = ask(sock, request);
        let Some(refusal) = refusal else {
            assert_eq!(answer["kind"], "ok", "{request}: {answer}");
            continue;
        };
        assert_eq!(answer["kind"], "error", "{request}: {answer}");
        let message = answer["message"].as_str().unwrap_or_default();
        assert!(message.contains(refusal), "{request}: {answer}");
    }
}
