//! The daemon is single-instance: a second `daemon` on the same runtime dir must
//! refuse (exit 0) without stealing the socket or colliding on the Tantivy writer
//! lock. Regression guard for the "two daemons" bug.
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

use big_indexd_client::{Client, ClientError, ErrorCode};
use daemon::{KillOnDrop, send_daemon_request, wait_socket};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, ExitStatus};
use std::thread::sleep;
use std::time::{Duration, Instant};

fn daemon(home: &Path, xdg_storage_home: &Path, run: &Path) -> Child {
    daemon::env_cmd(&["daemon"], home, xdg_storage_home, run)
        .spawn()
        .expect("spawn daemon")
}

fn seed_index(home: &Path, xdg_storage_home: &Path, run: &Path) {
    let reindex = daemon::env_cmd(&["reindex"], home, xdg_storage_home, run)
        .arg(home)
        .status()
        .unwrap();
    assert!(reindex.success());
}

/// The exit status of a daemon that has to give up on its own, within 8 s.
fn wait_for_refusal(child: &mut Child) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("second daemon did not exit: it should refuse the singleton lock");
        }
        sleep(Duration::from_millis(50));
    }
}

/// The raw reply line to a name query for "conf".
fn query_conf(sock: &Path) -> String {
    send_daemon_request(
        sock,
        r#"{"v":2,"cmd":"query","q":"conf","mode":"name","page":{"limit":5}}"#,
    )
}

#[test]
fn second_daemon_leaves_first_intact() {
    let base = scratch::scratch_dir("bs-singleton");
    let home = base.join("home");
    let xdg_storage_home = base.join("data");
    let run = base.join("run");
    std::fs::create_dir_all(home.join("docs")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    std::fs::write(home.join("docs/conf.txt"), "config alpha").unwrap();

    // Seed the index so the daemon has something to serve immediately.
    seed_index(&home, &xdg_storage_home, &run);

    let sock = run.join("biglinux/indexd.sock");
    let d1 = KillOnDrop(daemon(&home, &xdg_storage_home, &run));
    assert!(wait_socket(&sock), "d1 never bound socket");
    let inode_before = std::fs::metadata(&sock).unwrap().ino();

    // Second daemon must exit on its own (refused) within a few seconds.
    let mut d2 = daemon(&home, &xdg_storage_home, &run);
    let status = wait_for_refusal(&mut d2);
    assert!(
        status.success(),
        "refused daemon should exit 0, got {status:?}"
    );

    // The first daemon's socket must be untouched (not stolen/rebound).
    assert_eq!(
        inode_before,
        std::fs::metadata(&sock).unwrap().ino(),
        "second daemon stole the socket"
    );

    // The first daemon still answers a query (versioned protocol v2).
    let line = query_conf(&sock);
    assert!(
        line.contains("\"kind\":\"query\""),
        "d1 response not a query reply: {line}"
    );
    assert!(
        line.contains("conf.txt"),
        "d1 did not return the seeded file: {line}"
    );

    drop(d1); // kills the first daemon
}

/// Guards: recovery: a daemon started while a reindex holds the indexes fails,
/// so its unit starts it again, and a second reindex is refused also in a
/// session without a runtime directory.
#[test]
fn held_indexes_refuse_daemon_and_reindex() {
    let base = scratch::scratch_dir("bs-held-index");
    let (home, data, run) = (base.join("home"), base.join("data"), base.join("run"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(data.join("big-search")).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let held = std::fs::File::create(data.join("big-search/indexd.lock")).unwrap();
    held.lock().unwrap();

    let mut refused = daemon(&home, &data, &run);
    assert_eq!(wait_for_refusal(&mut refused).code(), Some(1));
    let reindex = daemon::env_cmd(&["reindex"], &home, &data, &run)
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .unwrap();
    assert_eq!(reindex.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&reindex.stderr);
    assert!(stderr.contains("another reindex"), "{stderr}");
    assert!(!data.join("big-search/index").exists());
}

/// Guards: persisted data: a daemon of a version that keeps its lock elsewhere,
/// still running after an upgrade, is known by its socket.
#[test]
fn listening_daemon_excludes_despite_lock() {
    let base = scratch::scratch_dir("bs-older-daemon");
    let (home, data, run) = (base.join("home"), base.join("data"), base.join("run"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(data.join("big-search")).unwrap();
    std::fs::create_dir_all(run.join("biglinux")).unwrap();
    let _older = std::os::unix::net::UnixListener::bind(run.join("biglinux/indexd.sock")).unwrap();

    let mut refused = daemon(&home, &data, &run);
    assert_eq!(wait_for_refusal(&mut refused).code(), Some(0));
    let reindex = daemon::env_cmd(&["reindex"], &home, &data, &run)
        .output()
        .unwrap();
    assert_eq!(reindex.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&reindex.stderr);
    assert!(stderr.contains("service is running"), "{stderr}");
    assert!(!data.join("big-search/index").exists());
}

/// A client past the limit learns the service is busy, not that it is gone, and
/// is served once another leaves.
#[test]
fn client_past_limit_told_busy() {
    let base = scratch::scratch_dir("bs-busy");
    let (home, data, run) = (base.join("home"), base.join("data"), base.join("run"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&run).unwrap();
    let sock = run.join("biglinux/indexd.sock");
    let _daemon = KillOnDrop(daemon(&home, &data, &run));
    assert!(wait_socket(&sock), "the daemon never bound its socket");

    let client = Client::new(&sock);
    let mut held: Vec<UnixStream> = (0..16)
        .map(|_| UnixStream::connect(&sock).unwrap())
        .collect();
    let refused = client.status();
    assert!(
        matches!(
            refused,
            Err(ClientError::Daemon {
                code: ErrorCode::Busy,
                ..
            })
        ),
        "{refused:?}"
    );
    held.pop();
    let deadline = Instant::now() + Duration::from_secs(8);
    while client.status().is_err() {
        assert!(Instant::now() < deadline, "the place was never freed");
        sleep(Duration::from_millis(20));
    }
}
