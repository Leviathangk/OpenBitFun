//! Controller-side viewer session manager for native Desktop.
//!
//! Three transport paths backed 100% by RustDesk:
//! 1. Primary Desktop path (`opened.rustdesk_port` + `opened.rustdesk_token` + native Flutter client):
//!    Opens an EasyTier `ViewerTunnel` to the controlled host's real RustDesk server port and
//!    spawns the native RustDesk Flutter desktop window directly (`--openbitfun-session`).
//!    Zero WebView, zero custom JS rendering or input translation — 100% native community RustDesk UX!
//! 2. Fallback loopback WebView path (`opened.rustdesk_port` + `opened.rustdesk_token` when the
//!    native Flutter client is not staged, e.g. Rust-only local dev):
//!    Spawns local `openbitfun-rustdesk --viewer` over the Link `ViewerTunnel`.
//! 3. Host-rendered viewer path (`opened.host_viewer_port` + `opened.host_viewer_path`):
//!    Opens a Link `ViewerTunnel` directly to the host's in-process RustDesk Web Viewer.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use openbitfun_link::Link;
use openbitfun_product_domains::remote_desktop::{
    RemoteDesktopCodec, RemoteDesktopOpenResponse, RemoteDesktopSessionConfig,
    RemoteDesktopTransportMode,
};
use openbitfun_services_core::process_manager::create_tokio_command;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin};
use tokio::sync::{oneshot, Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::binaries::{find_rustdesk_binary, find_rustdesk_client};
use crate::viewer_tunnel::ViewerTunnel;

const SIDECAR_PROTOCOL: u8 = 2;
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Callback invoked when a native RustDesk viewer window exits on its own (e.g. user closed the OS window).
/// Arguments: `(viewer_id, session_id, target_device_id)`.
pub type ViewerExitCallback = Arc<dyn Fn(String, String, String) + Send + Sync>;

/// Result of opening a local desktop viewer bridge or native RustDesk window.
#[derive(Debug, Clone)]
pub struct OpenedViewer {
    pub viewer_id: String,
    pub viewer_url: String,
    pub native_window: bool,
    pub native_clipboard: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SidecarViewerStart {
    protocol: u8,
    target_port: u16,
    password: String,
    token: String,
    max_width: u32,
    max_height: u32,
    fps: u32,
    bitrate_kbps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_codec: Option<String>,
    audio: bool,
    clipboard: bool,
    view_only: bool,
    swap_cmd_ctrl: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum SidecarViewerEvent {
    #[serde(rename_all = "camelCase")]
    Ready { port: u16, protocol: u8 },
    #[serde(rename_all = "camelCase")]
    Error { code: String },
    #[serde(other)]
    Other,
}

enum ActiveViewer {
    /// Native RustDesk Flutter desktop window supervised by a background exit-watcher task.
    Native {
        session_id: String,
        target_device_id: String,
        stdin: Option<ChildStdin>,
        close_tx: Option<oneshot::Sender<()>>,
        watcher: Option<JoinHandle<()>>,
    },
    /// Loopback WebView viewer (`openbitfun-rustdesk --viewer` or direct host web viewer tunnel).
    Loopback {
        session_id: String,
        target_device_id: String,
        tunnel: Option<ViewerTunnel>,
        child: Option<Child>,
        stdin: Option<ChildStdin>,
    },
}

impl ActiveViewer {
    fn target_info(&self) -> (String, String) {
        match self {
            Self::Native {
                session_id,
                target_device_id,
                ..
            }
            | Self::Loopback {
                session_id,
                target_device_id,
                ..
            } => (session_id.clone(), target_device_id.clone()),
        }
    }

    async fn shutdown(self) {
        match self {
            Self::Native {
                mut stdin,
                mut close_tx,
                mut watcher,
                ..
            } => {
                // Closing stdin triggers `OPENBITFUN_RUSTDESK_WATCH_STDIN=1` graceful exit.
                drop(stdin.take());
                if let Some(tx) = close_tx.take() {
                    let _ = tx.send(());
                }
                if let Some(handle) = watcher.take() {
                    let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
                }
            }
            Self::Loopback {
                mut stdin,
                mut child,
                mut tunnel,
                ..
            } => {
                drop(stdin.take());
                if let Some(mut child) = child.take() {
                    let exited =
                        tokio::time::timeout(Duration::from_millis(750), child.wait()).await;
                    if exited.is_err() {
                        let _ = child.kill().await;
                        let _ = child.wait().await;
                    }
                }
                if let Some(mut tunnel) = tunnel.take() {
                    tunnel.shutdown().await;
                }
            }
        }
    }
}

/// Manages active controller-side viewer tunnels and native RustDesk Flutter / sidecar processes.
#[derive(Default)]
pub struct RemoteDesktopViewerManager {
    viewers: Arc<Mutex<HashMap<String, ActiveViewer>>>,
    targets: Arc<StdMutex<HashMap<String, (String, String)>>>, // viewer_id -> (session_id, target_device_id)
    on_exit: StdMutex<Option<ViewerExitCallback>>,
}

impl RemoteDesktopViewerManager {
    /// Registers a callback invoked when a native RustDesk window closes on its own.
    pub fn set_exit_callback(&self, cb: ViewerExitCallback) {
        if let Ok(mut guard) = self.on_exit.lock() {
            *guard = Some(cb);
        }
    }

    /// Opens a controller viewer (native RustDesk Flutter window when installed, otherwise
    /// loopback viewer bridge) for an already-opened host session.
    #[allow(clippy::too_many_arguments)]
    pub async fn open(
        &self,
        link: Option<Arc<Link>>,
        target_device_id: String,
        target_device_name: &str,
        opened: &RemoteDesktopOpenResponse,
        config: &RemoteDesktopSessionConfig,
        theme: Option<&str>,
        locale: Option<&str>,
    ) -> Result<OpenedViewer, String> {
        if opened.transport_mode != RemoteDesktopTransportMode::RustdeskLink {
            return Err(
                "remote_desktop_upgrade_required: target device is running an older non-RustDesk build"
                    .to_string(),
            );
        }

        // Case 1: Host exposed raw RustDesk server port + one-time password.
        if let (Some(remote_rd_port), Some(rd_password)) =
            (opened.rustdesk_port, opened.rustdesk_token.as_ref())
        {
            // Case 1a (Primary Desktop path): Native RustDesk Flutter desktop client window!
            if let Some(client_bin) = find_rustdesk_client() {
                let (tunnel, local_rd_port) = if let Some(link) = link {
                    let t =
                        ViewerTunnel::open(link, target_device_id.clone(), remote_rd_port).await?;
                    let p = t.port();
                    (Some(t), p)
                } else {
                    (None, remote_rd_port)
                };

                let title = if target_device_name.trim().is_empty() {
                    "Remote Desktop".to_string()
                } else {
                    format!("{} · Remote Desktop", target_device_name.trim())
                };
                let mut cmd = create_tokio_command(&client_bin.executable);
                cmd.arg("--openbitfun-session")
                    .current_dir(&client_bin.work_dir)
                    .env("OPENBITFUN_RUSTDESK_SESSION", "1")
                    .env("OPENBITFUN_RUSTDESK_WATCH_STDIN", "1")
                    .env(
                        "OPENBITFUN_RUSTDESK_CONNECT",
                        format!("127.0.0.1:{local_rd_port}"),
                    )
                    .env("OPENBITFUN_RUSTDESK_PASSWORD", rd_password)
                    .env("OPENBITFUN_RUSTDESK_TITLE", &title)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());
                if let Some(t) = theme.map(str::trim).filter(|s| !s.is_empty()) {
                    cmd.env("OPENBITFUN_RUSTDESK_THEME", t);
                }
                if let Some(l) = locale.map(str::trim).filter(|s| !s.is_empty()) {
                    cmd.env("OPENBITFUN_RUSTDESK_LANG", l);
                }
                if config.view_only {
                    cmd.env("OPENBITFUN_RUSTDESK_VIEW_ONLY", "1");
                }
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        log::error!(
                            "Failed to spawn native RustDesk viewer ({}): {}",
                            client_bin.executable.display(),
                            e
                        );
                        if let Some(mut t) = tunnel {
                            t.shutdown().await;
                        }
                        return Err(format!("rustdesk_viewer_spawn_failed: {e}"));
                    }
                };
                let stdin = child.stdin.take();
                let stderr_tail = spawn_stderr_collector(child.stderr.take(), "viewer-native");

                // Brief startup sanity check so an immediate crash surfaces loudly as an error.
                tokio::time::sleep(Duration::from_millis(150)).await;
                if let Ok(Some(status)) = child.try_wait() {
                    drop(stdin);
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let detail = format_stderr_tail(&stderr_tail);
                    log::error!(
                        "Native RustDesk viewer ({}) exited before ready: status={} stderr={}",
                        client_bin.executable.display(),
                        status,
                        if detail.is_empty() {
                            "<empty>"
                        } else {
                            &detail
                        }
                    );
                    if let Some(mut t) = tunnel {
                        t.shutdown().await;
                    }
                    let suffix = if detail.is_empty() {
                        String::new()
                    } else {
                        format!(" ({detail})")
                    };
                    return Err(format!(
                        "rustdesk_viewer_exited_before_ready: status={status}{suffix}"
                    ));
                }

                let viewer_id = format!("rdv-{}", Uuid::new_v4().simple());
                let session_id = opened.session_id.clone();
                let (close_tx, close_rx) = oneshot::channel::<()>();

                let viewers_bg = Arc::clone(&self.viewers);
                let targets_bg = Arc::clone(&self.targets);
                let on_exit = self.on_exit.lock().ok().and_then(|g| g.clone());
                let vid_bg = viewer_id.clone();
                let sid_bg = session_id.clone();
                let tid_bg = target_device_id.clone();

                let watcher = tokio::spawn(async move {
                    let mut tunnel = tunnel;
                    let exited_by_user = tokio::select! {
                        biased;
                        _ = close_rx => {
                            let exited = tokio::time::timeout(
                                Duration::from_millis(1500),
                                child.wait(),
                            )
                            .await;
                            if exited.is_err() {
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                            }
                            false
                        }
                        _ = child.wait() => true,
                    };
                    if let Some(mut t) = tunnel.take() {
                        t.shutdown().await;
                    }
                    if exited_by_user {
                        if let Ok(mut map) = targets_bg.lock() {
                            map.remove(&vid_bg);
                        }
                        let _ = viewers_bg.lock().await.remove(&vid_bg);
                        if let Some(cb) = on_exit {
                            cb(vid_bg, sid_bg, tid_bg);
                        }
                    }
                });

                self.register(
                    viewer_id.clone(),
                    ActiveViewer::Native {
                        session_id,
                        target_device_id,
                        stdin,
                        close_tx: Some(close_tx),
                        watcher: Some(watcher),
                    },
                )
                .await;

                return Ok(OpenedViewer {
                    viewer_id,
                    viewer_url: String::new(),
                    native_window: true,
                    native_clipboard: config.enable_clipboard && !config.view_only,
                });
            }

            // Case 1b (Fallback when native Flutter client isn't staged): spawn local
            // `openbitfun-rustdesk --viewer` connecting over Link TCP.
            let bin = find_rustdesk_binary().ok_or_else(|| {
                "rustdesk_not_installed: openbitfun-rustdesk sidecar is not installed on this controller"
                    .to_string()
            })?;

            let (tunnel, local_rd_port) = if let Some(link) = link {
                let t = ViewerTunnel::open(link, target_device_id.clone(), remote_rd_port).await?;
                let p = t.port();
                (Some(t), p)
            } else {
                // Same-host loopback mode.
                (None, remote_rd_port)
            };

            let web_token = generate_session_token();
            let mut cmd = create_tokio_command(&bin.executable);
            cmd.arg("--viewer")
                .current_dir(&bin.work_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    log::error!(
                        "Failed to spawn RustDesk fallback viewer ({}): {}",
                        bin.executable.display(),
                        e
                    );
                    if let Some(mut t) = tunnel {
                        t.shutdown().await;
                    }
                    return Err(format!("rustdesk_viewer_spawn_failed: {e}"));
                }
            };
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| "rustdesk_viewer_spawn_failed: missing stdin".to_string())?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| "rustdesk_viewer_spawn_failed: missing stdout".to_string())?;
            let stderr_tail = spawn_stderr_collector(child.stderr.take(), "viewer-fallback");

            let preferred_codec = match config.codec {
                RemoteDesktopCodec::Hevc => Some("auto".to_string()),
                other => Some(other.as_str().to_string()),
            };
            let start = SidecarViewerStart {
                protocol: SIDECAR_PROTOCOL,
                target_port: local_rd_port,
                password: rd_password.clone(),
                token: web_token.clone(),
                max_width: clamp_optional(config.max_width, 640, 7680),
                max_height: clamp_optional(config.max_height, 360, 4320),
                fps: clamp_optional(config.target_fps, 5, 120),
                bitrate_kbps: clamp_optional(config.bitrate_kbps, 500, 100_000),
                preferred_codec,
                audio: config.enable_audio,
                clipboard: config.enable_clipboard && !config.view_only,
                view_only: config.view_only,
                swap_cmd_ctrl: config.swap_cmd_ctrl,
            };
            let mut line = serde_json::to_string(&start)
                .map_err(|e| format!("rustdesk_viewer_protocol_error: {e}"))?;
            line.push('\n');
            if let Err(e) = stdin.write_all(line.as_bytes()).await {
                drop(stdin);
                let _ = child.kill().await;
                if let Some(mut t) = tunnel {
                    t.shutdown().await;
                }
                return Err(format!("rustdesk_viewer_stdin_failed: {e}"));
            }
            let _ = stdin.flush().await;

            let mut reader = BufReader::new(stdout).lines();
            let ready = tokio::time::timeout(READY_TIMEOUT, async {
                while let Ok(Some(raw)) = reader.next_line().await {
                    if let Ok(evt) = serde_json::from_str::<SidecarViewerEvent>(&raw) {
                        match evt {
                            SidecarViewerEvent::Ready { port, protocol } => {
                                if protocol != SIDECAR_PROTOCOL {
                                    return Err("rustdesk_protocol_mismatch".to_string());
                                }
                                return Ok(port);
                            }
                            SidecarViewerEvent::Error { code } => return Err(code),
                            SidecarViewerEvent::Other => {}
                        }
                    }
                }
                Err("rustdesk_viewer_exited_before_ready".to_string())
            })
            .await
            .map_err(|_| "rustdesk_viewer_start_timeout".to_string());

            let web_port = match ready {
                Ok(Ok(p)) => p,
                Ok(Err(err)) | Err(err) => {
                    drop(stdin);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    let detail = format_stderr_tail(&stderr_tail);
                    log::error!(
                        "RustDesk fallback viewer ({}) failed before ready: err={} stderr={}",
                        bin.executable.display(),
                        err,
                        if detail.is_empty() {
                            "<empty>"
                        } else {
                            &detail
                        }
                    );
                    if let Some(mut t) = tunnel {
                        t.shutdown().await;
                    }
                    if detail.is_empty() {
                        return Err(err);
                    }
                    return Err(format!("{err}: {detail}"));
                }
            };

            // Drain stdout in background so the child never blocks on pipe buffers.
            tokio::spawn(async move { while let Ok(Some(_)) = reader.next_line().await {} });

            let viewer_id = format!("rdv-{}", Uuid::new_v4().simple());
            let viewer_url = format!("http://127.0.0.1:{web_port}/#v2.{web_token}");
            let native_clipboard = config.enable_clipboard && !config.view_only;
            self.register(
                viewer_id.clone(),
                ActiveViewer::Loopback {
                    session_id: opened.session_id.clone(),
                    target_device_id,
                    tunnel,
                    child: Some(child),
                    stdin: Some(stdin),
                },
            )
            .await;
            return Ok(OpenedViewer {
                viewer_id,
                viewer_url,
                native_window: false,
                native_clipboard,
            });
        }

        // Case 2: Host-rendered RustDesk Web Viewer (direct Link HTTP/WS tunnel).
        let remote_viewer_port = opened.host_viewer_port.ok_or_else(|| {
            "missing host_viewer_port in remote_desktop_open response".to_string()
        })?;
        let path = opened
            .host_viewer_path
            .as_deref()
            .filter(|p| p.starts_with('/'))
            .ok_or_else(|| {
                "missing host_viewer_path in remote_desktop_open response".to_string()
            })?;

        let (tunnel, local_port) = if let Some(link) = link {
            let t = ViewerTunnel::open(link, target_device_id.clone(), remote_viewer_port).await?;
            let p = t.port();
            (Some(t), p)
        } else {
            (None, remote_viewer_port)
        };

        let viewer_id = format!("rdv-{}", Uuid::new_v4().simple());
        let viewer_url = format!("http://127.0.0.1:{local_port}{path}");
        self.register(
            viewer_id.clone(),
            ActiveViewer::Loopback {
                session_id: opened.session_id.clone(),
                target_device_id,
                tunnel,
                child: None,
                stdin: None,
            },
        )
        .await;
        Ok(OpenedViewer {
            viewer_id,
            viewer_url,
            native_window: false,
            native_clipboard: false,
        })
    }

    async fn register(&self, viewer_id: String, viewer: ActiveViewer) {
        let info = viewer.target_info();
        if let Ok(mut map) = self.targets.lock() {
            map.insert(viewer_id.clone(), info);
        }
        self.viewers.lock().await.insert(viewer_id, viewer);
    }

    pub fn session_target(&self, viewer_id: &str) -> Option<(String, String)> {
        self.targets
            .lock()
            .ok()
            .and_then(|map| map.get(viewer_id).cloned())
    }

    pub async fn close(&self, viewer_id: &str) -> bool {
        if let Ok(mut map) = self.targets.lock() {
            map.remove(viewer_id);
        }
        let removed = self.viewers.lock().await.remove(viewer_id);
        if let Some(viewer) = removed {
            viewer.shutdown().await;
            true
        } else {
            false
        }
    }

    pub async fn close_all(&self) {
        if let Ok(mut map) = self.targets.lock() {
            map.clear();
        }
        let list: Vec<ActiveViewer> = self.viewers.lock().await.drain().map(|(_, v)| v).collect();
        for viewer in list {
            viewer.shutdown().await;
        }
    }
}

fn clamp_optional(value: u32, min: u32, max: u32) -> u32 {
    if value == 0 {
        0
    } else {
        value.clamp(min, max)
    }
}

fn spawn_stderr_collector(
    stderr: Option<ChildStderr>,
    role: &'static str,
) -> Arc<StdMutex<VecDeque<String>>> {
    let tail: Arc<StdMutex<VecDeque<String>>> =
        Arc::new(StdMutex::new(VecDeque::with_capacity(16)));
    let Some(stderr) = stderr else {
        return tail;
    };
    let tail_bg = Arc::clone(&tail);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let clipped: String = trimmed.chars().take(240).collect();
            log::warn!("openbitfun-rustdesk {role} stderr: {clipped}");
            if let Ok(mut buf) = tail_bg.lock() {
                if buf.len() >= 12 {
                    buf.pop_front();
                }
                buf.push_back(clipped);
            }
        }
    });
    tail
}

fn format_stderr_tail(tail: &Arc<StdMutex<VecDeque<String>>>) -> String {
    let Ok(guard) = tail.lock() else {
        return String::new();
    };
    let joined = guard.iter().cloned().collect::<Vec<_>>().join(" | ");
    joined.chars().take(400).collect()
}

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}
