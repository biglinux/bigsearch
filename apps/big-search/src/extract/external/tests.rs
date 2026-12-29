use super::*;
use crate::test_env::{fake_programs, scratch_dir};

/// What a program `name` running `script` says of a document, up to 1 MiB.
fn output_of(script: &str) -> Option<String> {
    let _programs = fake_programs(&[("antiword", script)]);
    let dir = scratch_dir("bs-external");
    let document = dir.join("a.doc");
    std::fs::write(&document, "document").unwrap();
    run_capped("antiword", &document, 1 << 20, &[]).map(|bytes| String::from_utf8(bytes).unwrap())
}

#[test]
fn output_read_up_to_cap() {
    let text =
        output_of("#!/bin/sh\ndd if=/dev/zero bs=1048576 count=2 2>/dev/null | tr '\\0' a\n")
            .unwrap();
    assert_eq!(text.len(), 1 << 20);
    assert!(text.bytes().all(|byte| byte == b'a'));
}

/// The loop ends by itself past the limit, so a missing one shows in the text
/// and not in a time the machine's load decides.
#[test]
fn spinning_program_stopped_by_cpu_time() {
    let text = output_of(
        "#!/bin/sh\necho 'first page'\ni=0\nwhile [ $i -lt 30000000 ]; do i=$((i+1)); done\necho 'last page'\n",
    );
    assert_eq!(text.as_deref(), Some("first page\n"));
}

#[test]
fn program_runs_under_limits() {
    let text = output_of("#!/bin/sh\nulimit -v\nulimit -t\n");
    let memory_kib = crate::settings::pdf_memory_limit_bytes() / 1024;
    assert_eq!(text, Some(format!("{memory_kib}\n2\n")));
}

/// How `script` ends under a deadline of 300 ms. `pause` waits a tenth of a
/// second without starting a process, whose time would count as progress.
fn end_under_deadline(script: &str) -> std::process::ExitStatus {
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(format!(
            "exec 3<> <(:)\npause() {{ read -r -t 0.1 -u 3; }}\n{script}\nexit 0"
        ))
        .process_group(0)
        .spawn()
        .unwrap();
    let deadline = Deadline::arm(&child, Duration::from_millis(300)).unwrap();
    let status = child.wait().unwrap();
    deadline.reap();
    status
}

/// A busy machine gives an idle-priority extractor little CPU, and a slow
/// disk keeps it waiting for its file: neither is a hang.
#[test]
fn working_extractor_outlives_deadline() {
    for work in [
        "for ((i = 0; i < 10000; i++)); do :; done",
        "read -r line </etc/passwd",
    ] {
        let ended = end_under_deadline(&format!("for turn in {{1..12}}; do {work}; pause; done"));
        assert!(ended.success(), "{work}: {ended}");
    }
}

#[test]
fn hung_extractor_killed_at_deadline() {
    use std::os::unix::process::ExitStatusExt;
    let ended = end_under_deadline("read -r -t 20 -u 3");
    assert_eq!(ended.signal(), Some(libc::SIGKILL));
}
