//! Origin/provenance IPC contract: apps can register a file origin and later ask
//! for it directly or as an opt-in query enrichment.
#![cfg(not(miri))]
#![expect(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions panic on setup failure"
)]
#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration test spawns the built big-search binary under test"
)]

mod daemon;
mod scratch;

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn env_cmd(args: &[&str], home: &Path, xdg_storage_home: &Path, run: &Path) -> Command {
    let mut command = daemon::env_cmd(args, home, xdg_storage_home, run);
    command.env("BIG_SEARCH_ORIGIN_WATCH", "0");
    command
}

fn send_daemon_request(sock: &Path, json: &str) -> String {
    let mut stream = UnixStream::connect(sock).expect("connect daemon");
    stream.write_all(json.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    line
}

fn wait_socket(sock: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if sock.exists() {
            return;
        }
        sleep(Duration::from_millis(50));
    }
    panic!("daemon never bound socket");
}

fn run_stdout(args: &[&str], home: &Path, xdg_storage_home: &Path, run: &Path) -> String {
    let output = env_cmd(args, home, xdg_storage_home, run)
        .output()
        .expect("spawn cli");
    assert!(
        output.status.success(),
        "args {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn reindex(home: &Path, xdg_storage_home: &Path, run: &Path) {
    assert!(
        env_cmd(
            &["reindex", home.to_str().unwrap()],
            home,
            xdg_storage_home,
            run
        )
        .status()
        .unwrap()
        .success()
    );
}

/// Start the daemon and return once it listens on `sock`.
fn serve(home: &Path, xdg_storage_home: &Path, run: &Path, sock: &Path) -> KillOnDrop {
    let daemon = KillOnDrop(
        env_cmd(&["daemon"], home, xdg_storage_home, run)
            .spawn()
            .unwrap(),
    );
    wait_socket(sock);
    daemon
}

#[test]
fn register_created_then_query_origin() {
    let base = scratch::scratch_dir("bs-origin-ipc");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    let run = base.join("run");
    std::fs::create_dir_all(home.join("docs")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let note = home.join("docs/note.txt");
    std::fs::write(&note, "remember this").unwrap();
    let note_path = note.to_string_lossy();

    reindex(&home, &xdg_storage_home, &run);

    let sock = run.join("biglinux/indexd.sock");
    let _daemon = serve(&home, &xdg_storage_home, &run, &sock);

    let register = format!(
        r#"{{"v":2,"cmd":"register_created","path":"{}","app_id":"big-text-editor"}}"#,
        note_path
    );
    assert!(send_daemon_request(&sock, &register).contains(r#""kind":"ok""#));
    // A path no source holds is no file of this index, nor one reached
    // through a symlink inside a source: the origin store refuses both.
    let outside = base.join("elsewhere/note.txt");
    std::fs::create_dir_all(base.join("elsewhere")).unwrap();
    std::fs::write(&outside, "elsewhere").unwrap();
    std::os::unix::fs::symlink(base.join("elsewhere"), home.join("docs/link")).unwrap();
    for asked in [outside, home.join("docs/link/note.txt")] {
        let refused = format!(
            r#"{{"v":2,"cmd":"register_created","path":"{}"}}"#,
            asked.to_string_lossy()
        );
        let reply = send_daemon_request(&sock, &refused);
        assert!(reply.contains(r#""kind":"error""#), "{reply}");
    }

    let origin = format!(r#"{{"v":2,"cmd":"origin","path":"{}"}}"#, note_path);
    let origin_reply = send_daemon_request(&sock, &origin);
    assert!(
        origin_reply.contains(r#""kind":"origin""#),
        "{origin_reply}"
    );
    assert!(
        origin_reply.contains(r#""kind":"app_created""#),
        "{origin_reply}"
    );
    assert!(
        origin_reply.contains("Created by Text Editor"),
        "{origin_reply}"
    );

    let query = r#"{"v":2,"cmd":"query","q":"note","mode":"name","include_origin":true,"page":{"limit":5}}"#;
    let query_reply = send_daemon_request(&sock, query);
    assert!(query_reply.contains(r#""kind":"query""#), "{query_reply}");
    assert!(query_reply.contains(r#""origin""#), "{query_reply}");
    assert!(query_reply.contains(r#""app_created""#), "{query_reply}");
}

#[test]
fn cli_exposes_origin_commands() {
    let base = scratch::scratch_dir("bs-origin-cli");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    let run = base.join("run");
    std::fs::create_dir_all(home.join("docs")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let note = home.join("docs/note.txt");
    std::fs::write(&note, "remember this").unwrap();
    let note_path = note.to_str().unwrap();

    reindex(&home, &xdg_storage_home, &run);

    let sock = run.join("biglinux/indexd.sock");
    let _daemon = serve(&home, &xdg_storage_home, &run, &sock);

    let created = run_stdout(
        &["register-created", note_path, "big-text-editor"],
        &home,
        &xdg_storage_home,
        &run,
    );
    assert_eq!(created.trim(), "ok");

    let origin = run_stdout(&["origin", note_path], &home, &xdg_storage_home, &run);
    assert!(origin.contains("kind: app_created"), "{origin}");
    assert!(origin.contains("label: Created by Text Editor"), "{origin}");
    assert!(origin.contains("source_app: big-text-editor"), "{origin}");

    // Read against the caller's folder, not the daemon's.
    let relative = daemon::env_cmd(&["origin", "note.txt"], &home, &xdg_storage_home, &run)
        .current_dir(home.join("docs"))
        .output()
        .unwrap();
    let relative = String::from_utf8_lossy(&relative.stdout);
    assert!(relative.contains("kind: app_created"), "{relative}");

    let query = run_stdout(&["--origin", "note"], &home, &xdg_storage_home, &run);
    assert!(query.contains("note.txt"), "{query}");
    assert!(query.contains("origin: Created by Text Editor"), "{query}");

    let capabilities = run_stdout(&["capabilities"], &home, &xdg_storage_home, &run);
    assert!(capabilities.contains("file_origin"), "{capabilities}");
    assert!(
        capabilities.contains("file_origin_register"),
        "{capabilities}"
    );
}

/// A move keeps where the file came from, whatever is recorded at the name it
/// takes, also after a rename nobody registered.
#[test]
fn registered_move_keeps_download_origin() {
    let base = scratch::scratch_dir("bs-origin-move");
    let (home, data, run) = (base.join("home"), base.join("data"), base.join("run"));
    let docs = home.join("docs");
    std::fs::create_dir_all(&docs).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join("biglinux/indexd.sock");
    let _daemon = serve(&home, &data, &run, &sock);
    let request = |cmd: &str, fields: &str| {
        send_daemon_request(&sock, &format!(r#"{{"v":2,"cmd":"{cmd}",{fields}}}"#))
    };
    let origin = |path: &Path| request("origin", &format!(r#""path":"{}""#, path.display()));
    let register_move = |src: &Path, dst: &Path| {
        let fields = format!(r#""src":"{}","dst":"{}""#, src.display(), dst.display());
        let reply = request("register_move", &fields);
        assert!(reply.contains(r#""kind":"ok""#), "{reply}");
    };
    let source = home.join("original.pdf");
    std::fs::write(&source, "pdf").unwrap();

    // The name it takes belonged to a file since deleted.
    let taken = docs.join("r.pdf");
    std::fs::write(&taken, "old").unwrap();
    request(
        "register_created",
        &format!(r#""path":"{}","app_id":"big-text-editor""#, taken.display()),
    );
    let copied = home.join("copied.pdf");
    std::fs::copy(&source, &copied).unwrap();
    let fields = format!(
        r#""src":"{}","dst":"{}""#,
        source.display(),
        copied.display()
    );
    request("register_copy", &fields);
    // As a download is recorded, which replaces no record of another kind.
    let changed = rusqlite::Connection::open(data.join("big-search/origin.sqlite"))
        .unwrap()
        .execute(
            "UPDATE file_origin SET kind = 'web_download' WHERE path = ?1",
            [copied.to_str().unwrap()],
        );
    assert_eq!(changed, Ok(1));
    std::fs::rename(&copied, &taken).unwrap();
    register_move(&copied, &taken);
    assert!(
        origin(&taken).contains("web_download"),
        "{}",
        origin(&taken)
    );

    // A rename nobody registered comes before the next move.
    let renamed = docs.join("renamed.pdf");
    std::fs::rename(&taken, &renamed).unwrap();
    let last = docs.join("last.pdf");
    std::fs::rename(&renamed, &last).unwrap();
    register_move(&renamed, &last);
    assert!(origin(&last).contains("web_download"), "{}", origin(&last));
}

/// Guards: privacy: what is recorded of where a file came from goes with the
/// file: a new file under a deleted one's name has no origin, and a renamed
/// file takes its own along. A save that deletes the original first keeps it.
#[test]
fn origin_leaves_with_its_file() {
    let base = scratch::scratch_dir("bs-origin-departures");
    let (home, data, run) = (base.join("home"), base.join("data"), base.join("run"));
    let docs = home.join("docs");
    std::fs::create_dir_all(docs.join("folder")).unwrap();
    std::fs::create_dir_all(docs.join("moved")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let names = [
        "deleted.zip",
        "saved.zip",
        "renamed.zip",
        "lost.zip",
        "folder/below.zip",
        "moved/below.zip",
    ];
    for name in names {
        std::fs::write(docs.join(name), name).unwrap();
    }
    reindex(&home, &data, &run);
    let sock = run.join("biglinux/indexd.sock");
    let _daemon = KillOnDrop(
        daemon::env_cmd(&["daemon"], &home, &data, &run)
            .env("BIG_SEARCH_ORIGIN_WATCH", "1")
            .spawn()
            .unwrap(),
    );
    wait_socket(&sock);
    let ask = |command: &str, name: &str| {
        let path = docs.join(name);
        send_daemon_request(
            &sock,
            &format!(r#"{{"v":2,"cmd":"{command}","path":"{}"}}"#, path.display()),
        )
    };
    let has_origin = |name: &str| ask("origin", name).contains("app_created");
    // The watches are placed once a change is indexed.
    std::fs::write(docs.join("watched.zip"), "").unwrap();
    assert!(daemon::settles(|| {
        !daemon::query_paths(&sock, "name", "watched", &home)
            .1
            .is_empty()
    }));
    for name in names {
        assert!(ask("register_created", name).contains(r#""kind":"ok""#));
        assert!(has_origin(name), "{name}");
    }

    std::fs::remove_file(docs.join("deleted.zip")).unwrap();
    std::fs::remove_file(docs.join("saved.zip")).unwrap();
    std::fs::write(docs.join("saved.zip"), "saved again").unwrap();
    std::fs::rename(docs.join("renamed.zip"), docs.join("kept.zip")).unwrap();
    std::fs::rename(docs.join("lost.zip"), docs.join("lost-too.zip")).unwrap();
    std::fs::remove_file(docs.join("lost-too.zip")).unwrap();
    std::fs::rename(docs.join("folder"), base.join("elsewhere")).unwrap();
    std::fs::rename(docs.join("moved"), docs.join("arrived")).unwrap();

    let count = || -> i64 {
        rusqlite::Connection::open(data.join("big-search/origin.sqlite"))
            .unwrap()
            .query_row("SELECT count(*) FROM file_origin", [], |row| row.get(0))
            .unwrap()
    };
    assert!(
        daemon::settles_within(Duration::from_secs(40), || count() == 3),
        "{} records left",
        count()
    );
    std::fs::create_dir_all(docs.join("folder")).unwrap();
    std::fs::create_dir_all(docs.join("moved")).unwrap();
    for name in names.into_iter().filter(|name| *name != "saved.zip") {
        std::fs::write(docs.join(name), "another file").unwrap();
        assert!(!has_origin(name), "{name}");
    }
    for name in ["saved.zip", "kept.zip", "arrived/below.zip"] {
        assert!(has_origin(name), "{name}");
    }
}
