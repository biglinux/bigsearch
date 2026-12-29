use super::*;
use crate::test_env::scratch_dir;

#[test]
fn only_regular_files_opened() {
    let dir = scratch_dir("bs-regular");
    let file = dir.join("b.txt");
    std::fs::write(&file, "beta").unwrap();
    let link = dir.join("link.txt");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for opened in [&file, &link] {
        let mut text = String::new();
        open(opened).unwrap().read_to_string(&mut text).unwrap();
        assert_eq!(text, "beta", "{}", opened.display());
    }
    assert!(open_with(&link, libc::O_NOFOLLOW, OnLease::Fail).is_err());
    assert!(open(&dir).is_none());
}

#[test]
fn failing_disk_is_no_refusal() {
    let unopened = |code| Unopened::from(io::Error::from_raw_os_error(code));
    assert!(matches!(unopened(libc::EACCES), Unopened::Forbidden));
    assert!(matches!(unopened(libc::EIO), Unopened::Unreadable));
    assert!(matches!(unopened(libc::EMFILE), Unopened::Busy));
}

/// Samba oplocks and NFS delegations hold such leases.
#[test]
fn leased_file_passed_over() {
    let dir = scratch_dir("bs-lease");
    let path = dir.join("shared.txt");
    std::fs::write(&path, "beta").unwrap();
    let mut holder = crate::test_env::hold_write_lease(&path);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = done_tx.send(open(&path).is_none());
    });
    let skipped = done_rx.recv_timeout(std::time::Duration::from_secs(10));
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(skipped, Ok(true), "the reader waits on the lease break");
}
