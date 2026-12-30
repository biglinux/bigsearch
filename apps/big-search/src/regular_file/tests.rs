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

    let folder = dir.join("folder");
    std::fs::create_dir(&folder).unwrap();
    let fifo = dir.join("fifo");
    crate::test_env::make_fifo(&fifo);
    let socket = dir.join("socket");
    let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    // The person may not read it, and it still holds no text.
    let locked = dir.join("locked");
    crate::test_env::make_fifo(&locked);
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    for path in [&folder, &fifo, &socket, &locked, Path::new("/dev/null")] {
        for on_lease in [OnLease::Fail, OnLease::Wait] {
            assert!(
                matches!(open_with(path, 0, on_lease), Err(Unopened::NotAFile)),
                "{}",
                path.display()
            );
        }
    }
    assert!(matches!(
        open_with(&link, libc::O_NOFOLLOW, OnLease::Fail),
        Err(Unopened::NotAFile)
    ));
}

/// Without it every open would take the older path, which gives the same answers.
#[test]
fn newer_kernel_checks_the_type() {
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap();
    let mut numbers = release
        .split(['.', '-'])
        .map(|part| part.parse::<u32>().ok());
    let version = (numbers.next().flatten(), numbers.next().flatten());
    assert_eq!(
        *KERNEL_CHECKS_TYPE,
        version >= (Some(7), Some(2)),
        "{release}"
    );
}

/// A kernel before 7.2 refuses the same files.
#[test]
fn older_kernel_refuses_alike() {
    let dir = scratch_dir("bs-older-kernel");
    let file = dir.join("b.txt");
    std::fs::write(&file, "beta").unwrap();
    let link = dir.join("link.txt");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let fifo = dir.join("fifo");
    crate::test_env::make_fifo(&fifo);
    let refused = |path: &Path, flags| open_checked(path, flags).err()?.raw_os_error();
    for path in [Path::new("/"), &fifo, Path::new("/dev/null")] {
        assert_eq!(refused(path, 0), Some(EFTYPE), "{}", path.display());
    }
    assert_eq!(refused(&link, libc::O_NOFOLLOW), Some(EFTYPE));
    assert_eq!(refused(&dir.join("none"), 0), Some(libc::ENOENT));
    let text = io::read_to_string(open_checked(&link, 0).unwrap()).unwrap();
    assert_eq!(text, "beta");

    let mut holder = crate::test_env::hold_write_lease(&file);
    let leased = refused(&file, libc::O_NONBLOCK);
    holder.kill().unwrap();
    holder.wait().unwrap();
    assert_eq!(leased, Some(libc::EWOULDBLOCK));
}

/// A FUSE server is told of the flag and may answer a read with `EAGAIN`.
#[test]
fn opened_file_waits_for_its_reads() {
    use std::os::fd::AsRawFd as _;
    let dir = scratch_dir("bs-blocking");
    let path = dir.join("b.txt");
    std::fs::write(&path, "beta").unwrap();
    let file = open_with(&path, 0, OnLease::Fail).ok().unwrap();
    // SAFETY: the descriptor is open, and `F_GETFL` takes no argument.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    assert_eq!(flags & libc::O_NONBLOCK, 0);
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
