use super::*;

/// Clients do not authenticate the daemon: the socket and its directory
/// are this user's alone.
#[test]
fn socket_and_directory_private() {
    let base = crate::test_env::scratch_dir("bs-ipc-mode");
    let sock = base.join("biglinux/indexd.sock");
    let _listener = bind_private_socket(&sock).unwrap();
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&sock), 0o600);
    assert_eq!(mode(&base.join("biglinux")), 0o700);
}

/// A symlink planted where the runtime directory goes is refused, and the
/// directory it points at keeps its mode.
#[test]
fn symlinked_runtime_dir_refused() {
    let base = crate::test_env::scratch_dir("bs-ipc-link");
    let target = base.join("theirs");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&target, base.join("biglinux")).unwrap();
    assert!(bind_private_socket(&base.join("biglinux/indexd.sock")).is_err());
    let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755);
}

/// The admission check compares the uid the kernel reports for the peer.
#[test]
fn peer_uid_from_kernel() {
    let (ours, _theirs) = UnixStream::pair().unwrap();
    // SAFETY: getuid(2) has no arguments and cannot fail.
    assert_eq!(peer_uid(&ours), Some(unsafe { libc::getuid() }));
}

/// Clients of later protocols are told the version whatever their request
/// holds, and one of this protocol what it got wrong.
#[test]
fn refused_requests_say_why() {
    let code = |text: &str| match read_request(text) {
        Ok(body) => panic!("{text} was taken for {body:?}"),
        Err(Reply::Error { code, .. }) => code,
        Err(other) => panic!("{text}: {other:?}"),
    };
    for (text, expected) in [
        (r#"{"v":3,"cmd":"status"}"#, ErrorCode::UnsupportedVersion),
        (r#"{"v":3,"ask":"query"}"#, ErrorCode::UnsupportedVersion),
        (r#"{"cmd":"status"}"#, ErrorCode::BadRequest),
        (r#"{"v":2,"cmd":"no_such"}"#, ErrorCode::BadRequest),
        (
            r#"{"v":2,"cmd":"query","q":"a","mode":"nome"}"#,
            ErrorCode::BadRequest,
        ),
        ("not json", ErrorCode::BadRequest),
    ] {
        assert_eq!(code(text), expected, "{text}");
    }
    assert!(matches!(
        read_request(r#"{"v":2,"cmd":"status"}"#),
        Ok(RequestBody::Status)
    ));
}

#[test]
fn request_line_capped() {
    let cap = MAX_REQUEST_BYTES as usize;
    let mut line = Vec::new();
    let mut at_cap = vec![b' '; cap - 1];
    at_cap.push(b'\n');
    assert_eq!(
        read_capped_line(&mut at_cap.as_slice(), &mut line).unwrap(),
        cap
    );
    at_cap.insert(0, b' ');
    assert!(read_capped_line(&mut at_cap.as_slice(), &mut line).is_err());
}
