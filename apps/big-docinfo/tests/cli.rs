//! The command as the file manager's menu uses it.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests run the built binary; argv is fixed and the output is small"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CONTRACT: &str = "CONTRATO DE LOCAÇÃO RESIDENCIAL\n\nLOCADORA: Marta Ribeiro Saldanha, aposentada.\n\nPorto Alegre, 22 de abril de 2026.\n";

fn scratch(name: &str) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.subsec_nanos());
    let dir = std::env::temp_dir().join(format!(
        "big-docinfo-{name}-{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    // Created here and only here: a path someone else planted fails the test.
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .expect("create a fresh scratch directory");
    dir
}

fn run(args: &[&str]) -> Output {
    // The source language, whatever catalogs the machine has installed.
    Command::new(env!("CARGO_BIN_EXE_big-docinfo"))
        .args(args)
        .env_remove("LANGUAGE")
        .env("LC_ALL", "C.UTF-8")
        .output()
        .expect("spawn big-docinfo")
}

fn arg(p: &Path) -> &str {
    p.to_str().expect("utf-8 test path")
}

#[test]
fn suggests_free_name_keeping_extension() {
    let dir = scratch("suggest");
    let doc = dir.join("scan0001.txt");
    fs::write(&doc, CONTRACT).expect("write");
    fs::write(
        dir.join("2026-04-22 Contrato de Locação Residencial.txt"),
        "taken",
    )
    .expect("write");

    let out = run(&["--json", arg(&doc)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["kind"], "contrato");
    assert_eq!(json["date"], "2026-04-22");
    assert_eq!(
        json["suggested_name"],
        "2026-04-22 Contrato de Locação Residencial.txt"
    );
    assert_eq!(
        json["free_name"],
        "2026-04-22 Contrato de Locação Residencial (2).txt"
    );
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn document_without_suggestion_keeps_name() {
    let dir = scratch("nothing");
    let doc = dir.join("scan0002.txt");
    fs::write(&doc, "uma linha solta, sem mais nada,\n").expect("write");
    let out = run(&["--json", arg(&doc)]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["suggested_name"], serde_json::Value::Null);
    assert_eq!(json["free_name"], "scan0002.txt");
    assert_eq!(json["kept_name"], true);
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn rename_never_replaces_an_existing_file() {
    let dir = scratch("noreplace");
    let doc = dir.join("a.txt");
    let other = dir.join("b.txt");
    fs::write(&doc, "mine").expect("write");
    fs::write(&other, "theirs").expect("write");

    let out = run(&["rename", arg(&doc), "b.txt"]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(&doc).expect("a kept"), "mine");
    assert_eq!(fs::read_to_string(&other).expect("b kept"), "theirs");
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn rename_keeps_extension_refuses_paths() {
    let dir = scratch("rename");
    let doc = dir.join("a.pdf");
    fs::write(&doc, "x").expect("write");

    for bad in ["", ".", "..", "../escape.pdf", "sub/dir.pdf"] {
        assert!(
            !run(&["rename", arg(&doc), bad]).status.success(),
            "{bad:?} accepted"
        );
    }
    assert!(doc.exists());

    let out = run(&["rename", arg(&doc), "contrato-2026"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!doc.exists());
    assert_eq!(
        fs::read_to_string(dir.join("contrato-2026.pdf")).expect("renamed"),
        "x"
    );
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn file_without_text_is_an_error() {
    let dir = scratch("empty");
    let doc = dir.join("image.png");
    fs::write(&doc, [0x89, b'P', b'N', b'G', 0, 0, 0, 0]).expect("write");
    let out = run(&["--json", arg(&doc)]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn fifo_never_waited_for() {
    let dir = scratch("fifo");
    let fifo = dir.join("notes.txt");
    let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(made.success());
    let out = Command::new("timeout")
        .args(["20", env!("CARGO_BIN_EXE_big-docinfo"), arg(&fifo)])
        .output()
        .expect("spawn big-docinfo");
    assert_eq!(out.status.code(), Some(1));
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn uninformative_document_keeps_its_name() {
    let dir = scratch("kept");
    let doc = dir.join("Planilha de horas.txt");
    fs::write(&doc, "12 345 678\n9 10 11\n").expect("write");
    let out = run(&["--json", arg(&doc)]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["kept_name"], true);
    assert_eq!(json["free_name"], "Planilha de horas.txt");
    fs::remove_dir_all(dir).expect("cleanup");
}

#[test]
fn report_escapes_control_characters() {
    let dir = scratch("escape");
    let doc = dir.join("scan0002.txt");
    fs::write(&doc, format!("\u{1b}]0;x\u{7}{CONTRACT}")).expect("write");
    let out = run(&[arg(&doc)]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf-8");
    assert!(!text.contains(['\u{1b}', '\u{7}']), "{text:?}");
    let _ = fs::remove_dir_all(&dir);
}

/// The README's table gives the exit statuses.
#[test]
fn usage_error_exits_two() {
    assert_eq!(run(&["--bogus", "x", "y"]).status.code(), Some(2));
}

#[test]
fn unreadable_file_cause_named() {
    use std::os::unix::fs::PermissionsExt;
    let dir = scratch("unreadable");
    let locked = dir.join("locked.txt");
    fs::write(&locked, CONTRACT).expect("write");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
    let opaque = dir.join("opaque.bin");
    fs::write(&opaque, [0u8, 1, 2, 3]).expect("write");
    let cases = [
        (dir.join("missing.txt"), "moved or deleted"),
        (locked, "permission"),
        (opaque, "no readable text"),
    ];
    for (file, cause) in &cases {
        let out = run(&[arg(file)]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{}", file.display());
        assert!(stderr.contains(cause), "{}: {stderr}", file.display());
    }
    fs::remove_dir_all(dir).expect("cleanup");
}
