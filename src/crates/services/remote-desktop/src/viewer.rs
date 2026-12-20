//! Controller-side viewer session manager for native Desktop.
//!
//! Two transport paths backed 100% by RustDesk:
//! 1. Preferred Desktop path (`opened.rustdesk_port` + `opened.rustdesk_token`):
//!    Opens a Link `ViewerTunnel` to the controlled host's real RustDesk server port,
//!    spawns local `openbitfun-rustdesk --viewer`, and returns its loopback WebView URL.
//!    Because the controller runs a real local RustDesk client, native OS-to-OS bidirectional
//!    clipboard, RustDesk FileManager, native audio playback, and WebCodecs video all run
//!    natively over OpenBitFun Link with zero custom glue!
//! 2. Host-rendered viewer path (`opened.host_viewer_port` + `opened.host_viewer_path`):
//!    Opens a Link `ViewerTunnel` directly to the host's in-process RustDesk Web Viewer
//!    (used when the local sidecar is absent or for browser/mobile sessions).

use std::collections::HashMap;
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
use tokio::process::{Child, ChildStdin};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::binaries::find_rustdesk_binary;
use crate::viewer_tunnel::ViewerTunnel;

const SIDECAR_PROTOCOL: u8 = 2;
const READY_TIMEOUT: Duration = Duration::from_secs(15);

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

struct ActiveViewer {
    session_id: String,
    target_device_id: String,
    tunnel: Option<ViewerTunnel>,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
}

impl ActiveViewer {
    async fn shutdown(mut self) {
        drop(self.stdin.take());
        if let Some(mut child) = self.child.take() {
            let exited = tokio::time::timeout(Duration::from_millis(750), child.wait()).await;
            if exited.is_err() {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        if let Some(mut tunnel) = self.tunnel.take() {
            tunnel.shutdown().await;
        }
    }
}

/// Manages active controller-side viewer tunnels and local `openbitfun-rustdesk --viewer` sidecars.
#[derive(Default)]
pub struct RemoteDesktopViewerManager {
    viewers: Mutex<HashMap<String, ActiveViewer>>,
    targets: StdMutex<HashMap<String, (String, String)>>, // viewer_id -> (session_id, target_device_id)
}

impl RemoteDesktopViewerManager {
    /// Opens a controller viewer bridge for an already-opened host session.
    ///
    /// Returns `(viewer_id, loopback_viewer_url, native_clipboard_active)`.
    pub async fn open(
        &self,
        link: Option<Arc<Link>>,
        target_device_id: String,
        opened: &RemoteDesktopOpenResponse,
        config: &RemoteDesktopSessionConfig,
    ) -> Result<(String, String, bool), String> {
        if opened.transport_mode != RemoteDesktopTransportMode::RustdeskLink {
            return Err(
                "remote_desktop_upgrade_required: target device is running an older non-RustDesk build"
                    .to_string(),
            );
        }

        // Case 1: Host exposed raw RustDesk server port + one-time password -> spawn local
        // `openbitfun-rustdesk --viewer` connecting over Link TCP for full native RustDesk UX!
        if let (Some(remote_rd_port), Some(rd_password)) =
            (opened.rustdesk_port, opened.rustdesk_token.as_ref())
        {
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
                .stderr(Stdio::inherit());
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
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
                    if let Some(mut t) = tunnel {
                        t.shutdown().await;
                    }
                    return Err(err);
                }
            };

            // Drain stdout in background so the child never blocks on pipe buffers.
            tokio::spawn(async move { while let Ok(Some(_)) = reader.next_line().await {} });

            let viewer_id = format!("rdv-{}", Uuid::new_v4().simple());
            let viewer_url = format!("http://127.0.0.1:{web_port}/#v2.{web_token}");
            let native_clipboard = config.enable_clipboard && !config.view_only;
            self.register(
                viewer_id.clone(),
                ActiveViewer {
                    session_id: opened.session_id.clone(),
                    target_device_id,
                    tunnel,
                    child: Some(child),
                    stdin: Some(stdin),
                },
            )
            .await;
            return Ok((viewer_id, viewer_url, native_clipboard));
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
            ActiveViewer {
                session_id: opened.session_id.clone(),
                target_device_id,
                tunnel,
                child: None,
                stdin: None,
            },
        )
        .await;
        Ok((viewer_id, viewer_url, false))
    }

    async fn register(&self, viewer_id: String, viewer: ActiveViewer) {
        if let Ok(mut map) = self.targets.lock() {
            map.insert(
                viewer_id.clone(),
                (viewer.session_id.clone(), viewer.target_device_id.clone()),
            );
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

fn generate_session_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        hex.push_str(&format!("{b:02x}"));
    }
    hex
}
