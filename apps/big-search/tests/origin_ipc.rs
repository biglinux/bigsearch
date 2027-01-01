//! Where a file came from, over the socket: a client records it, then asks for it
//! alone or with the hits of a query.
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

use daemon::{Sandbox, ask, path_cmd, send_daemon_request};
use std::path::Path;
use std::time::Duration;

#[test]
fn register_created_then_query_origin() {
    let sandbox = Sandbox::new("bs-origin-ipc");
    let note = sandbox.docs.join("note.txt");
    std::fs::write(&note, "remember this").unwrap();
    let note_path = note.to_string_lossy();

    sandbox.reindex();
    let _daemon = sandbox.start();

    let register = format!(
        r#"{{"v":2,"cmd":"register_created","path":"{}","app_id":"big-text-editor"}}"#,
        note_path
    );
    assert!(send_daemon_request(&sandbox.sock, &register).contains(r#""kind":"ok""#));
    // No source holds the first path, and the second leads out through a link.
    let outside = sandbox.base.join("elsewhere/note.txt");
    std::fs::create_dir_all(sandbox.base.join("elsewhere")).unwrap();
    std::fs::write(&outside, "elsewhere").unwrap();
    std::os::unix::fs::symlink(sandbox.base.join("elsewhere"), sandbox.docs.join("link")).unwrap();
    let through_link = sandbox.docs.join("link/note.txt");
    let climbing = sandbox.docs.join("../docs/note.txt");
    for asked in [outside.as_path(), &through_link, &climbing] {
        let reply = ask(&sandbox.sock, &path_cmd("register_created", asked));
        assert_eq!(reply["code"], "outside_sources", "{reply}");
    }

    // The same file by a name outside every source: its origin is not told, since
    // the daemon does not look at the file.
    std::fs::hard_link(&note, sandbox.base.join("elsewhere/twin.txt")).unwrap();
    let twin = sandbox.base.join("elsewhere/twin.txt");
    let reply = ask(&sandbox.sock, &path_cmd("origin", &twin));
    assert_eq!(reply["kind"], "origin", "{reply}");
    assert_eq!(reply["origin"], serde_json::Value::Null, "{reply}");
    let reply = ask(&sandbox.sock, &path_cmd("origin", &climbing));
    assert_eq!(reply["code"], "outside_sources", "{reply}");
    // Nor does a move from that name take the origin of the file inside.
    let arrived = sandbox.docs.join("arrived.txt");
    std::fs::write(&arrived, "another file").unwrap();
    let moved = serde_json::json!({"v": 2, "cmd": "register_move", "src": twin, "dst": arrived});
    assert_eq!(ask(&sandbox.sock, &moved)["kind"], "ok");
    let reply = ask(&sandbox.sock, &path_cmd("origin", &arrived));
    assert_eq!(reply["kind"], "origin", "{reply}");
    assert_ne!(reply["origin"]["kind"], "app_created", "{reply}");

    let origin = format!(r#"{{"v":2,"cmd":"origin","path":"{}"}}"#, note_path);
    let origin_reply = send_daemon_request(&sandbox.sock, &origin);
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
    let query_reply = send_daemon_request(&sandbox.sock, query);
    assert!(query_reply.contains(r#""kind":"query""#), "{query_reply}");
    assert!(query_reply.contains(r#""origin""#), "{query_reply}");
    assert!(query_reply.contains(r#""app_created""#), "{query_reply}");
}

#[test]
fn cli_exposes_origin_commands() {
    let sandbox = Sandbox::new("bs-origin-cli");
    let note = sandbox.docs.join("note.txt");
    std::fs::write(&note, "remember this").unwrap();
    let note_path = note.to_str().unwrap();

    sandbox.reindex();
    let _daemon = sandbox.start();

    let created = sandbox.stdout_of(&["register-created", note_path, "big-text-editor"]);
    assert_eq!(created.trim(), "ok");

    let origin = sandbox.stdout_of(&["origin", note_path]);
    assert!(origin.contains("kind: app_created"), "{origin}");
    assert!(origin.contains("label: Created by Text Editor"), "{origin}");
    assert!(origin.contains("source_app: big-text-editor"), "{origin}");

    // Read against the caller's folder, not the daemon's.
    let relative = sandbox
        .command(&["origin", "note.txt"])
        .current_dir(&sandbox.docs)
        .output()
        .unwrap();
    let relative = String::from_utf8_lossy(&relative.stdout);
    assert!(relative.contains("kind: app_created"), "{relative}");

    let query = sandbox.stdout_of(&["--origin", "note"]);
    assert!(query.contains("note.txt"), "{query}");
    assert!(query.contains("origin: Created by Text Editor"), "{query}");

    let capabilities = sandbox.stdout_of(&["capabilities"]);
    assert!(capabilities.contains("file_origin"), "{capabilities}");
    assert!(
        capabilities.contains("file_origin_register"),
        "{capabilities}"
    );
}

#[test]
fn registered_move_keeps_download_origin() {
    let sandbox = Sandbox::new("bs-origin-move");
    let Sandbox {
        home,
        docs,
        data,
        sock,
        ..
    } = &sandbox;
    let _daemon = sandbox.start();
    let request = |cmd: &str, fields: &str| {
        send_daemon_request(sock, &format!(r#"{{"v":2,"cmd":"{cmd}",{fields}}}"#))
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
    // No request records a download, so the store is told it is one.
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

/// A new file under a deleted one's name must not show where the other came from.
#[test]
fn origin_leaves_with_its_file() {
    let sandbox = Sandbox::new("bs-origin-departures");
    let Sandbox {
        base,
        home,
        docs,
        data,
        sock,
        ..
    } = &sandbox;
    std::fs::create_dir_all(docs.join("folder")).unwrap();
    std::fs::create_dir_all(docs.join("moved")).unwrap();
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
    sandbox.reindex();
    let _daemon = sandbox.start();
    let answer = |command: &str, name: &str| ask(sock, &path_cmd(command, &docs.join(name)));
    let has_origin = |name: &str| answer("origin", name)["origin"]["kind"] == "app_created";
    // The watches are in place once a change is indexed.
    std::fs::write(docs.join("watched.zip"), "").unwrap();
    assert!(daemon::settles(|| {
        !daemon::query_paths(sock, "name", "watched", home)
            .1
            .is_empty()
    }));
    for name in names {
        assert_eq!(answer("register_created", name)["kind"], "ok");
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
