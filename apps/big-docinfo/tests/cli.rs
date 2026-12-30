//! The command as the file manager's menu uses it.

#![allow(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "the tests run the built binary; argv is fixed and the output is small"
)]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

const CONTRACT: &str = "CONTRATO DE LOCAÇÃO RESIDENCIAL\n\nLOCADORA: Marta Ribeiro Saldanha, aposentada.\n\nPorto Alegre, 22 de abril de 2026.\n";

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
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("scan0001.txt");
    fs::write(&doc, CONTRACT).expect("write");
    fs::write(
        dir.path()
            .join("2026-04-22 Contrato de Locação Residencial.txt"),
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
}

#[test]
fn document_without_suggestion_keeps_name() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("scan0002.txt");
    fs::write(&doc, "uma linha solta, sem mais nada,\n").expect("write");
    let out = run(&["--json", arg(&doc)]);
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("json");
    assert_eq!(json["suggested_name"], serde_json::Value::Null);
    assert_eq!(json["free_name"], "scan0002.txt");
    assert_eq!(json["kept_name"], true);
}

#[test]
fn rename_never_replaces_an_existing_file() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("a.txt");
    let other = dir.path().join("b.txt");
    fs::write(&doc, "mine").expect("write");
    fs::write(&other, "theirs").expect("write");

    let out = run(&["rename", arg(&doc), "b.txt"]);
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(&doc).expect("a kept"), "mine");
    assert_eq!(fs::read_to_string(&other).expect("b kept"), "theirs");
}

/// The dialog shows the escaped name, and pressing OK there changes nothing.
#[test]
fn shown_name_renames_nothing() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("a\u{202e}b.txt");
    fs::write(&doc, "12345").expect("write");
    let report = String::from_utf8(run(&[arg(&doc)]).stdout).expect("utf-8");
    let shown = report
        .lines()
        .last()
        .and_then(|line| line.strip_prefix("Name: "));
    assert_eq!(shown, Some("a\\u{202e}b.txt"));
    assert!(run(&["rename", arg(&doc), shown.unwrap()]).status.success());
    assert!(doc.exists());
}

#[test]
fn rename_keeps_extension_refuses_paths() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("a.pdf");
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
        fs::read_to_string(dir.path().join("contrato-2026.pdf")).expect("renamed"),
        "x"
    );
}

#[test]
fn file_without_text_is_an_error() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("image.png");
    fs::write(&doc, [0x89, b'P', b'N', b'G', 0, 0, 0, 0]).expect("write");
    let out = run(&["--json", arg(&doc)]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn fifo_never_waited_for() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let fifo = dir.path().join("notes.txt");
    let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
    assert!(made.success());
    let out = Command::new("timeout")
        .args(["20", env!("CARGO_BIN_EXE_big-docinfo"), arg(&fifo)])
        .output()
        .expect("spawn big-docinfo");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn uninformative_document_keeps_its_name() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("Planilha de horas.txt");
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
}

#[test]
fn report_escapes_control_characters() {
    let dir = tempfile::tempdir().expect("a scratch folder");
    let doc = dir.path().join("scan0002.txt");
    fs::write(&doc, format!("\u{1b}]0;x\u{7}{CONTRACT}")).expect("write");
    let out = run(&[arg(&doc)]);
    assert!(out.status.success());
    let text = String::from_utf8(out.stdout).expect("utf-8");
    assert!(!text.contains(['\u{1b}', '\u{7}']), "{text:?}");
}

/// The README's table gives the exit statuses.
#[test]
fn usage_error_exits_two() {
    assert_eq!(run(&["--bogus", "x", "y"]).status.code(), Some(2));
}

#[test]
fn unreadable_file_cause_named() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().expect("a scratch folder");
    let locked = dir.path().join("locked.txt");
    fs::write(&locked, CONTRACT).expect("write");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).expect("chmod");
    let opaque = dir.path().join("opaque.bin");
    fs::write(&opaque, [0u8, 1, 2, 3]).expect("write");
    let cases = [
        (dir.path().join("missing.txt"), "moved or deleted"),
        (locked, "permission"),
        (opaque, "no readable text"),
    ];
    for (file, cause) in &cases {
        let out = run(&[arg(file)]);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{}", file.display());
        assert!(stderr.contains(cause), "{}: {stderr}", file.display());
    }
}
