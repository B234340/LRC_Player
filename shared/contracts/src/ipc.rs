// IPC implementation: Unix domain socket server/client for single-instance and ScanRequest delivery.
use serde::{Deserialize, Serialize};

#[cfg(unix)]
mod unix_ipc {
    use super::*;
    use anyhow::Result;

    use std::path::{Path, PathBuf};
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

    /// Try to bind to the socket path. If successful, start server later.
    pub async fn try_bind_socket(path: &Path) -> Result<bool> {
        // remove stale socket if exists
        let _ = std::fs::remove_file(path);
        match UnixListener::bind(path) {
            Ok(_) => Ok(true),
            Err(e) => {
                // bind failed — another instance may exist
                tracing::debug!("bind failed: {}", e);
                Ok(false)
            }
        }
    }

    /// Start an IPC server on the given socket path. Incoming JSON messages are forwarded to `scan_tx`.
    pub async fn start_server(path: &Path, scan_tx: mpsc::Sender<ScanRequest>) -> Result<()> {
        // Ensure old socket removed
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path)?;
        tracing::info!("IPC server listening on {:?}", path);

        tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((mut stream, _addr)) => {
                        let mut buf = Vec::new();
                        // read all until EOF
                        match stream.read_to_end(&mut buf).await {
                            Ok(_) => {
                                if let Ok(req) = serde_json::from_slice::<ScanRequest>(&buf) {
                                    let _ = scan_tx.try_send(req);
                                } else {
                                    tracing::warn!("received invalid IPC message");
                                }
                            }
                            Err(e) => tracing::warn!("IPC read error: {}", e),
                        }
                    }
                    Err(e) => {
                        tracing::warn!("IPC accept error: {}", e);
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Send a ScanRequest to an existing server socket.
    pub async fn send_scan_request(path: &Path, req: &ScanRequest) -> Result<()> {
        let mut stream = UnixStream::connect(path).await?;
        let bytes = serde_json::to_vec(req)?;
        stream.write_all(&bytes).await?;
        stream.shutdown().await?;
        Ok(())
    }

    pub fn default_socket_path() -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push("lrc_player.sock");
        p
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
