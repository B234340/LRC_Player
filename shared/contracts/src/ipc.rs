// IPC implementation: Unix domain socket server/client for single-instance and ScanRequest delivery.
use serde::{Deserialize, Serialize};

#[cfg(unix)]
mod unix_ipc {
    use super::*;
    use anyhow::Result;

    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::sync::mpsc;

    #[derive(Serialize, Deserialize, Debug)]
    pub struct ScanRequest {
        pub paths: Vec<String>,
        pub lrc_paths: Vec<String>,
        pub excludes: Vec<String>,
        pub cancel: bool,
        /// `paths` + `lrc_paths` are all of the library's folders: the scan also removes
        /// tracks outside them (folders removed from the library). Partial scans (e.g. the
        /// command line) leave it off.
        #[serde(default)]
        pub full_library: bool,
    }

    /// Largest request accepted and the time a client has to deliver it.
    const MAX_REQUEST_BYTES: u64 = 1024 * 1024;
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// Whether this process may serve `path`: `false` when another process already answers
    /// on it. A socket file nobody answers on (left behind by a crash) is stale and is
    /// removed, so a live socket is never taken over.
    pub async fn try_bind_socket(path: &Path) -> Result<bool> {
        if UnixStream::connect(path).await.is_ok() {
            return Ok(false);
        }
        let _ = std::fs::remove_file(path);
        Ok(true)
    }

    /// Start an IPC server on the given socket path. Incoming JSON messages are forwarded to `scan_tx`.
    pub async fn start_server(path: &Path, scan_tx: mpsc::Sender<ScanRequest>) -> Result<()> {
        // Only reached after `try_bind_socket`; a leftover file would make bind fail.
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        // Only the owner may talk to the scan server.
        let _ = std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600));
        tracing::info!("IPC server listening on {:?}", path);

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _addr)) => {
                        // Each client is served on its own task: one that never closes its
                        // side must not block the others (or the accept loop).
                        let scan_tx = scan_tx.clone();
                        tokio::spawn(async move {
                            match tokio::time::timeout(REQUEST_TIMEOUT, read_request(stream)).await {
                                Ok(Ok(Some(req))) => {
                                    let _ = scan_tx.send(req).await;
                                }
                                Ok(Ok(None)) => tracing::warn!("received invalid IPC message"),
                                Ok(Err(e)) => tracing::warn!("IPC read error: {}", e),
                                Err(_) => tracing::warn!("IPC client timed out"),
                            }
                        });
                    }
                    Err(e) => {
                        // Usually transient (out of file descriptors): keep serving.
                        tracing::warn!("IPC accept error: {}", e);
                        tokio::time::sleep(Duration::from_millis(200)).await;
                    }
                }
            }
        });

        Ok(())
    }

    /// Reads one request (everything until EOF, at most [`MAX_REQUEST_BYTES`]).
    async fn read_request(stream: UnixStream) -> std::io::Result<Option<ScanRequest>> {
        let mut buf = Vec::new();
        stream.take(MAX_REQUEST_BYTES + 1).read_to_end(&mut buf).await?;
        if buf.len() as u64 > MAX_REQUEST_BYTES {
            return Ok(None);
        }
        Ok(serde_json::from_slice(&buf).ok())
    }

    /// Send a ScanRequest to an existing server socket.
    pub async fn send_scan_request(path: &Path, req: &ScanRequest) -> Result<()> {
        let mut stream = UnixStream::connect(path).await?;
        let bytes = serde_json::to_vec(req)?;
        stream.write_all(&bytes).await?;
        stream.shutdown().await?;
        Ok(())
    }

    /// Per-user socket: in `$XDG_RUNTIME_DIR` when there is one, else in the temp folder under
    /// a name with the user id (a fixed shared name in `/tmp` would belong to whoever started
    /// first and lock everyone else out).
    pub fn default_socket_path() -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|d| d.is_dir()) {
            return dir.join("lrc_player.sock");
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        let uid = unsafe { libc::geteuid() };
        std::env::temp_dir().join(format!("lrc_player-{uid}.sock"))
    }
    
}

#[cfg(unix)]
pub use unix_ipc::*;

#[cfg(not(unix))]
mod fallback {
    use super::*;
    use anyhow::Result;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};
    use tokio::sync::mpsc;

    static FALLBACK_SCAN_TX: OnceLock<Mutex<Option<mpsc::Sender<ScanRequest>>>> = OnceLock::new();

    #[derive(Serialize, Deserialize, Debug, Clone)]
    pub struct ScanRequest {
        pub paths: Vec<String>,
        pub lrc_paths: Vec<String>,
        pub excludes: Vec<String>,
        pub cancel: bool,
        /// `paths` + `lrc_paths` are all of the library's folders: the scan also removes
        /// tracks outside them (folders removed from the library). Partial scans (e.g. the
        /// command line) leave it off.
        #[serde(default)]
        pub full_library: bool,
    }

    pub async fn try_bind_socket(_path: &Path) -> Result<bool> {
        // Windows fallback does not yet support single-instance socket locking.
        Ok(true)
    }

    pub async fn start_server(
        _path: &Path,
        scan_tx: mpsc::Sender<ScanRequest>,
    ) -> Result<()> {
        let tx_slot = FALLBACK_SCAN_TX.get_or_init(|| Mutex::new(None));
        let mut guard = tx_slot.lock().unwrap();
        *guard = Some(scan_tx);
        Ok(())
    }

    pub async fn send_scan_request(_path: &Path, req: &ScanRequest) -> Result<()> {
        if let Some(mutex) = FALLBACK_SCAN_TX.get() {
            let guard = mutex.lock().unwrap();
            if let Some(tx) = guard.as_ref() {
                tx.try_send(req.clone())?;
                return Ok(());
            }
        }

        Err(anyhow::anyhow!("IPC not initialized on this platform"))
    }

    pub fn default_socket_path() -> PathBuf {
        std::env::temp_dir().join("lrc_player.sock")
    }
}

#[cfg(not(unix))]
pub use fallback::*;
