//! The scan socket: a live server is never taken over, stale sockets are replaced, and one
//! misbehaving client cannot block or crash the server.
#![cfg(unix)]

use std::path::PathBuf;
use std::time::Duration;

use lrc_player_shared::ipc::*;
use tokio::io::AsyncWriteExt;
use tokio::net::UnixStream;
use tokio::sync::mpsc;

fn socket_path(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "lrc_ipc_{tag}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("s.sock")
}

fn request(path: &str) -> ScanRequest {
    ScanRequest {
        paths: vec![path.into()],
        lrc_paths: Vec::new(),
        excludes: Vec::new(),
        cancel: false,
        full_library: false,
    }
}

#[tokio::test]
async fn a_live_server_is_not_taken_over_but_a_stale_socket_is_replaced() {
    let path = socket_path("live");
    // Nothing there yet: free to serve.
    assert!(try_bind_socket(&path).await.unwrap());

    let (tx, mut rx) = mpsc::channel(4);
    start_server(&path, tx).await.unwrap();

    // A second instance finds the first one answering and must leave its socket alone.
    assert!(!try_bind_socket(&path).await.unwrap());
    assert!(path.exists());
    send_scan_request(&path, &request("/a")).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(got.paths, ["/a"]);

    // A leftover file that nobody listens on (crashed instance) is stale: it may be replaced.
    let stale = socket_path("stale");
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap()); // file stays, no listener
    assert!(stale.exists());
    assert!(try_bind_socket(&stale).await.unwrap());
    assert!(!stale.exists(), "stale socket removed");
}

#[tokio::test]
async fn an_idle_or_oversized_client_does_not_block_the_server() {
    let path = socket_path("abuse");
    let (tx, mut rx) = mpsc::channel(4);
    start_server(&path, tx).await.unwrap();

    // A client that connects and never sends or closes.
    let _idle = UnixStream::connect(&path).await.unwrap();
    // A client that sends far more than any request.
    let mut big = UnixStream::connect(&path).await.unwrap();
    let _ = big.write_all(&vec![b'x'; 3 * 1024 * 1024]).await;
    let _ = big.shutdown().await;

    // A well-behaved request still goes through promptly.
    send_scan_request(&path, &request("/ok")).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap().unwrap();
    assert_eq!(got.paths, ["/ok"]);
}

#[test]
fn the_socket_is_private_to_the_user() {
    let path = default_socket_path();
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        std::env::var_os("XDG_RUNTIME_DIR").is_some() || name.starts_with("lrc_player-"),
        "without a per-user directory the name carries the user id: {name}"
    );
}
