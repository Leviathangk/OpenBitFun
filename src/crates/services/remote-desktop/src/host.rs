//! Controlled-host session lifecycle supervising the standalone `openbitfun-rustdesk`
//! sidecar over stdin/stdout JSON and an OpenBitFun Link virtual TCP tunnel.
//!
//! Security & privacy invariants:
//! - Enforces `remote_control_allowed` on every `open_session`, `control_session`, and
//!   unlock/lock attempt.
//! - Auto-unlocks a locked host ONLY when the host has locally opted in (`RemoteUnlockManager`)
//!   and the session is interactive (`!view_only`). Passwords stay strictly local.
//! - Never spawns public RustDesk rendezvous/relay traffic; all media, clipboard, input,
//!   and file-transfer traffic rides over OpenBitFun Link's encrypted P2P tunnel.

use std::collections::{HashMap, VecDeque};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use openbitfun_link::Link;
use openbitfun_product_domains::remote_desktop::{
    RemoteDesktopCapabilities, RemoteDesktopCloseRequest, RemoteDesktopCloseResponse,
    RemoteDesktopCodec, RemoteDesktopControlAction, RemoteDesktopControlRequest,
    RemoteDesktopControlResponse, RemoteDesktopDisplayInfo, RemoteDesktopHostSessionInfo,
    RemoteDesktopHostStatusResponse, RemoteDesktopLocalSetupStatus, RemoteDesktopOpenRequest,
    RemoteDesktopOpenResponse, RemoteDesktopRouteTier, RemoteDesktopSetupAction,
    RemoteDesktopStats, RemoteDesktopTransportMode,
};
use openbitfun_services_core::process_manager::create_tokio_command;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin};
use tokio::sync::Mutex;
use tokio::task::AbortHandle;
use uuid::Uuid;

use crate::binaries::find_rustdesk_binary;
use crate::ports::{route_tier_from_mesh, STREAM_SLOTS};
use crate::tunnel::{HostViewerTcpTunnel, HostViewerUdpTunnel};
use crate::unlock::RemoteUnlockManager;

const SIDECAR_PROTOCOL: u8 = 2;
const PROBE_TIMEOUT: Duration = Duration::from_secs(12);
const READY_TIMEOUT: Duration = Duration::from_secs(15);

/// Supplies the active OpenBitFun Link runtime to the host manager.
pub trait LinkProvider: Send + Sync {
    fn link(&self) -> Option<Arc<Link>>;
}

pub type HostIndicatorCallback = Arc<dyn Fn(RemoteDesktopHostStatusResponse) + Send + Sync>;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidecarProbe {
    protocol: u8,
    input: bool,
    screen: bool,
    portal: bool,
    hevc: bool,
    #[serde(default)]
    engine: String,
    #[serde(default)]
    codecs: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SidecarHostStart {
    protocol: u8,
    token: String,
    max_width: u32,
    max_height: u32,
    fps: u32,
    bitrate_kbps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    preferred_codec: Option<String>,
    audio: bool,
    view_only: bool,
    swap_cmd_ctrl: bool,
    host_viewer: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum SidecarEvent {
    #[serde(rename_all = "camelCase")]
    Ready {
        port: u16,
        #[serde(default)]
        rustdesk_port: Option<u16>,
        #[serde(default)]
        rustdesk_udp_port: Option<u16>,
        protocol: u8,
        input: bool,
        hevc: bool,
        #[serde(default)]
        codecs: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    Layout {
        active: u32,
        displays: Vec<SidecarDisplay>,
    },
    #[serde(rename_all = "camelCase")]
    Stats { stats: SidecarTelemetry },
    #[serde(rename_all = "camelCase")]
    Error { code: String },
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SidecarDisplay {
    id: u32,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale: f32,
    primary: bool,
}

impl SidecarDisplay {
    fn into_domain(self) -> RemoteDesktopDisplayInfo {
        RemoteDesktopDisplayInfo {
            id: self.id.to_string(),
            name: format!("Display {}", self.id + 1),
            width: self.width,
            height: self.height,
            scale_factor: self.scale.max(1.0),
            refresh_hz: 60,
            is_primary: self.primary,
            is_virtual: false,
            origin_x: self.x,
            origin_y: self.y,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct SidecarTelemetry {
    fps: f32,
    bitrate_kbps: u32,
    target_kbps: u32,
    rtt_ms: u32,
    width: u32,
    height: u32,
    encode_ms: f32,
    decode_ms: f32,
    frames_encoded: u64,
    frames_presented: u64,
    frames_dropped: u64,
    codec: String,
    hardware_encoder: bool,
    audio: bool,
}

enum HostTunnel {
    Tcp(HostViewerTcpTunnel),
    Udp(HostViewerUdpTunnel),
}

impl HostTunnel {
    async fn shutdown(self) {
        match self {
            Self::Tcp(t) => t.shutdown().await,
            Self::Udp(u) => u.shutdown().await,
        }
    }
}

struct ActiveHostSession {
    session_id: String,
    virtual_port: u16,
    controller_name: String,
    controller_device_id: Option<String>,
    controller_peer_id: Option<u32>,
    view_only: bool,
    started_at_ms: u64,
    child: Child,
    stdin: Option<ChildStdin>,
    tunnel: Option<HostTunnel>,
    watcher: AbortHandle,
    telemetry: Arc<RwLock<SidecarTelemetry>>,
    displays: Arc<RwLock<(u32, Vec<RemoteDesktopDisplayInfo>)>>,
}

impl ActiveHostSession {
    async fn shutdown(mut self) {
        // Closing stdin signals `openbitfun-rustdesk` to restore any changed display
        // resolution, release held keys, and exit cleanly.
        drop(self.stdin.take());
        if let Some(tunnel) = self.tunnel.take() {
            tunnel.shutdown().await;
        }
        self.watcher.abort();
        let exited = tokio::time::timeout(Duration::from_millis(1500), self.child.wait()).await;
        if exited.is_err() {
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
    }
}

#[derive(Default)]
struct HostSessions {
    sessions: Mutex<HashMap<String, ActiveHostSession>>,
    status_cache: StdMutex<Vec<RemoteDesktopHostSessionInfo>>,
    indicator: StdMutex<Option<HostIndicatorCallback>>,
}

impl HostSessions {
    fn emit_indicator(&self, remote_control_allowed: bool) {
        let status = self.host_status(remote_control_allowed);
        let cb = self.indicator.lock().ok().and_then(|g| g.clone());
        if let Some(cb) = cb {
            cb(status);
        }
    }

    fn update_status_cache(&self, sessions: &HashMap<String, ActiveHostSession>) {
        let mut list: Vec<RemoteDesktopHostSessionInfo> = sessions
            .values()
            .map(|s| {
                let display_name = s
                    .displays
                    .read()
                    .ok()
                    .and_then(|guard| {
                        let (active, list) = &*guard;
                        list.get(*active as usize)
                            .or_else(|| list.first())
                            .map(|d| d.name.clone())
                    })
                    .unwrap_or_else(|| "Display 1".to_string());
                RemoteDesktopHostSessionInfo {
                    session_id: s.session_id.clone(),
                    view_only: Some(s.view_only),
                    controller_name: s.controller_name.clone(),
                    controller_device_id: s.controller_device_id.clone(),
                    started_at_ms: s.started_at_ms,
                    display_name,
                    transport_mode: RemoteDesktopTransportMode::RustdeskLink,
                    route_tier: RemoteDesktopRouteTier::Unknown,
                    privacy_screen_active: false,
                }
            })
            .collect();
        list.sort_by_key(|s| s.started_at_ms);
        if let Ok(mut cache) = self.status_cache.lock() {
            *cache = list;
        }
    }

    fn host_status(&self, remote_control_allowed: bool) -> RemoteDesktopHostStatusResponse {
        let active_sessions = self
            .status_cache
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        RemoteDesktopHostStatusResponse {
            active_sessions,
            remote_control_allowed,
        }
    }

    async fn track(
        self: &Arc<Self>,
        session: ActiveHostSession,
        watcher: tokio::task::JoinHandle<()>,
        permission: Arc<dyn Fn() -> bool + Send + Sync>,
    ) {
        let id = session.session_id.clone();
        let virtual_port = session.virtual_port;
        let viewer_closed = match &session.tunnel {
            Some(HostTunnel::Tcp(t)) => Some(t.closed()),
            _ => None,
        };
        {
            let mut guard = self.sessions.lock().await;
            guard.insert(id.clone(), session);
            self.update_status_cache(&guard);
        }
        self.emit_indicator(permission());

        // A force-quit controller cannot send remote_desktop_close. Observe
        // both tunnel expiry and unexpected sidecar exit, without keeping
        // the manager alive. Explicit close removes the session first.
        let registry = Arc::downgrade(self);
        tokio::spawn(async move {
            let reason = tokio::select! {
                _ = async {
                    match viewer_closed {
                        Some(closed) => closed.await,
                        None => std::future::pending().await,
                    }
                } => "viewer_disconnected",
                result = watcher => {
                    if matches!(result, Err(e) if e.is_cancelled()) { return; }
                    "sidecar_exited"
                }
            };
            if let Some(registry) = registry.upgrade() {
                if registry.close(&id, permission()).await.closed {
                    log::info!(
                        "Reclaimed remote desktop session: reason={reason}, port={virtual_port}"
                    );
                }
            }
        });
    }

    async fn close(&self, id: &str, remote_control_allowed: bool) -> RemoteDesktopCloseResponse {
        let removed = {
            let mut guard = self.sessions.lock().await;
            let s = guard.remove(id);
            if s.is_some() {
                self.update_status_cache(&guard);
            }
            s
        };
        if let Some(session) = removed {
            self.emit_indicator(remote_control_allowed);
            session.shutdown().await;
            RemoteDesktopCloseResponse { closed: true }
        } else {
            RemoteDesktopCloseResponse { closed: false }
        }
    }

    // A force-quit phone leaves TCP established until Link's timeout. A new
    // controller node cannot own those old sockets. With no unambiguous node
    // change, only replace a viewer that already lost its last stream.
    async fn retire_abandoned(&self, controller: &str, peer_id: Option<u32>, allowed: bool) {
        let removed = {
            let mut guard = self.sessions.lock().await;
            let removed: Vec<_> = guard
                .extract_if(|_, session| {
                    if session.controller_device_id.as_deref() != Some(controller) {
                        return false;
                    }
                    let Some(HostTunnel::Tcp(tunnel)) = &session.tunnel else {
                        return false;
                    };
                    let restarted = session
                        .controller_peer_id
                        .zip(peer_id)
                        .is_some_and(|(old, new)| old != new);
                    restarted || tunnel.retire_if_detached()
                })
                .map(|(_, session)| session)
                .collect();
            if removed.is_empty() {
                return;
            }
            self.update_status_cache(&guard);
            removed
        };
        self.emit_indicator(allowed);
        log::info!(
            "Reclaiming abandoned remote desktop viewers before reopen: count={}",
            removed.len()
        );
        for session in removed {
            session.shutdown().await;
        }
    }
}

/// Supervises incoming Remote Desktop sessions on the controlled host.
pub struct RemoteDesktopHostManager {
    registry: Arc<HostSessions>,
    unlock: Arc<RemoteUnlockManager>,
    permission_check: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl Default for RemoteDesktopHostManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteDesktopHostManager {
    pub fn new() -> Self {
        Self::with_permission_check(|| true)
    }

    pub fn with_permission_check(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            registry: Arc::default(),
            unlock: Arc::new(RemoteUnlockManager::new()),
            permission_check: Arc::new(check),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_unlock(
        unlock: Arc<RemoteUnlockManager>,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        Self {
            registry: Arc::default(),
            unlock,
            permission_check: Arc::new(check),
        }
    }

    pub fn set_indicator_callback(&self, cb: HostIndicatorCallback) {
        if let Ok(mut guard) = self.registry.indicator.lock() {
            *guard = Some(cb);
        }
    }

    pub fn unlock_manager(&self) -> Arc<RemoteUnlockManager> {
        Arc::clone(&self.unlock)
    }

    pub fn host_status(&self, remote_control_allowed: bool) -> RemoteDesktopHostStatusResponse {
        self.registry.host_status(remote_control_allowed)
    }

    /// Passive capability inspection. Never triggers OS permission dialogs.
    pub async fn inspect(
        &self,
        remote_control_allowed: bool,
        _include_displays: bool,
    ) -> RemoteDesktopCapabilities {
        self.unlock.refresh().await;
        let allow_unlock = self.unlock.can_unlock().await;
        let screen_locked = self.unlock.is_screen_locked();
        let supports_lock = self.unlock.supports_lock();
        let active_sessions = self.registry.sessions.lock().await.len() as u32;

        if let Some(reason) = self.unlock.display_error() {
            return RemoteDesktopCapabilities {
                supported: false,
                remote_control_allowed,
                permissions_granted: false,
                screen_recording_granted: false,
                input_control_granted: false,
                permission_reason: Some(reason.to_string()),
                platform: host_platform().to_string(),
                engine: "rustdesk".to_string(),
                active_sessions,
                allow_unlock_device: allow_unlock,
                screen_locked,
                ..Default::default()
            };
        }

        let probe = run_sidecar_probe(false, false).await;
        match probe {
            Ok(p) => {
                let codecs: Vec<RemoteDesktopCodec> = p
                    .codecs
                    .iter()
                    .filter_map(|c| RemoteDesktopCodec::from_wire(c))
                    .collect();
                let codecs = if codecs.is_empty() {
                    default_codecs(p.hevc)
                } else {
                    codecs
                };
                let perm_reason = if !p.screen && !p.portal {
                    Some("screen_recording_required".to_string())
                } else if !p.input && !p.portal {
                    Some("input_permission_required".to_string())
                } else {
                    None
                };
                RemoteDesktopCapabilities {
                    supported: true,
                    remote_control_allowed,
                    permissions_granted: (p.screen && p.input) || p.portal,
                    screen_recording_granted: p.screen || p.portal,
                    input_control_granted: p.input || p.portal,
                    permission_reason: perm_reason,
                    platform: host_platform().to_string(),
                    codecs,
                    supports_444: false,
                    supports_audio: true,
                    supports_clipboard: true,
                    mobile_clipboard_limits: None,
                    supports_virtual_display: false,
                    supports_privacy_screen: false,
                    supports_link_udp: true,
                    displays: Vec::new(),
                    active_sessions,
                    engine: if p.engine.is_empty() {
                        "rustdesk".to_string()
                    } else {
                        p.engine
                    },
                    sunshine_installed: false,
                    moonlight_installed: false,
                    rustdesk_installed: true,
                    supports_host_viewer: true,
                    supports_glass_link: false,
                    supports_rustdesk_link: true,
                    supports_file_transfer: true,
                    supports_lock_and_disconnect: supports_lock,
                    allow_unlock_device: allow_unlock,
                    screen_locked,
                }
            }
            Err(reason) => RemoteDesktopCapabilities {
                supported: false,
                remote_control_allowed,
                permissions_granted: false,
                screen_recording_granted: false,
                input_control_granted: false,
                permission_reason: Some(reason),
                platform: host_platform().to_string(),
                engine: "rustdesk".to_string(),
                active_sessions,
                allow_unlock_device: allow_unlock,
                screen_locked,
                ..Default::default()
            },
        }
    }

    /// Opens a new RustDesk remote desktop session on this controlled host.
    pub async fn open_session(
        &self,
        request: RemoteDesktopOpenRequest,
        remote_control_allowed: bool,
        link_provider: Option<&dyn LinkProvider>,
    ) -> Result<RemoteDesktopOpenResponse, String> {
        if !remote_control_allowed || !(self.permission_check)() {
            return Err(
                "remote_control_disabled: Allow other devices to control this device is turned off"
                    .to_string(),
            );
        }

        // Auto-unlock the controlled host if it is currently screen-locked and the user
        // opted in locally ("Allow unlocking this device"). View-only sessions never unlock.
        let needs_unlock = self.unlock.preflight(request.config.view_only).await?;
        let unlocked_automatically = if needs_unlock {
            let check = Arc::clone(&self.permission_check);
            self.unlock
                .unlock_guarded(request.config.view_only, move || {
                    remote_control_allowed && check()
                })
                .await?
        } else {
            false
        };

        let bin = find_rustdesk_binary().ok_or_else(|| {
            "rustdesk_not_installed: openbitfun-rustdesk sidecar is not installed on this device"
                .to_string()
        })?;

        let link = link_provider.and_then(|p| p.link());
        let mut controller_peer_id = None;
        if request.host_viewer {
            if let (Some(link), Some(controller)) = (
                link.as_ref(),
                request
                    .controller_device_id
                    .as_deref()
                    .filter(|id| !id.trim().is_empty()),
            ) {
                if let Some(node) = link.node() {
                    controller_peer_id = node.controller_peer_id(controller).await;
                }
                self.registry
                    .retire_abandoned(controller, controller_peer_id, remote_control_allowed)
                    .await;
            }
        }

        // Reserve an unused Link virtual TCP slot.
        let virtual_port = {
            let guard = self.registry.sessions.lock().await;
            STREAM_SLOTS
                .iter()
                .copied()
                .find(|slot| !guard.values().any(|s| s.virtual_port == *slot))
                .ok_or_else(|| {
                    "remote_desktop_busy: all remote desktop session slots are in use".to_string()
                })?
        };

        let token = generate_session_token();
        let mut cmd = create_tokio_command(&bin.executable);
        cmd.arg("--host")
            .current_dir(&bin.work_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| {
            log::error!(
                "Failed to spawn openbitfun-rustdesk host ({}): {}",
                bin.executable.display(),
                e
            );
            format!("rustdesk_spawn_failed: {e}")
        })?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "rustdesk_spawn_failed: missing stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "rustdesk_spawn_failed: missing stdout".to_string())?;
        let stderr_tail = spawn_stderr_collector(child.stderr.take());

        let preferred_codec = match request.config.codec {
            RemoteDesktopCodec::Hevc => Some("auto".to_string()),
            other => Some(other.as_str().to_string()),
        };
        let start_msg = SidecarHostStart {
            protocol: SIDECAR_PROTOCOL,
            token: token.clone(),
            max_width: clamp_optional(request.config.max_width, 640, 7680),
            max_height: clamp_optional(request.config.max_height, 360, 4320),
            fps: clamp_optional(request.config.target_fps, 5, 120),
            bitrate_kbps: clamp_optional(request.config.bitrate_kbps, 500, 100_000),
            preferred_codec,
            audio: request.config.enable_audio,
            view_only: request.config.view_only,
            swap_cmd_ctrl: request.config.swap_cmd_ctrl,
            host_viewer: request.host_viewer,
        };
        let mut line = serde_json::to_string(&start_msg)
            .map_err(|e| format!("rustdesk_protocol_error: {e}"))?;
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("rustdesk_stdin_failed: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| format!("rustdesk_stdin_failed: {e}"))?;

        let mut reader = BufReader::new(stdout).lines();
        let ready = tokio::time::timeout(READY_TIMEOUT, async {
            while let Ok(Some(raw)) = reader.next_line().await {
                if let Ok(evt) = serde_json::from_str::<SidecarEvent>(&raw) {
                    match evt {
                        SidecarEvent::Ready {
                            port,
                            rustdesk_port,
                            rustdesk_udp_port,
                            protocol,
                            input,
                            hevc,
                            codecs,
                        } => {
                            if protocol != SIDECAR_PROTOCOL {
                                return Err("rustdesk_protocol_mismatch".to_string());
                            }
                            return Ok((
                                port,
                                rustdesk_port,
                                rustdesk_udp_port,
                                input,
                                hevc,
                                codecs,
                            ));
                        }
                        SidecarEvent::Error { code } => return Err(code),
                        _ => {}
                    }
                }
            }
            Err("rustdesk_exited_before_ready".to_string())
        })
        .await
        .map_err(|_| "rustdesk_start_timeout".to_string());

        let (
            primary_port,
            _rustdesk_local_port,
            rustdesk_udp_local_port,
            _input,
            hevc,
            wire_codecs,
        ) = match ready {
            Ok(Ok(v)) => v,
            Ok(Err(err)) | Err(err) => {
                drop(stdin);
                let _ = child.kill().await;
                let status = child.wait().await.ok();
                tokio::time::sleep(Duration::from_millis(50)).await;
                let detail = format_stderr_tail(&stderr_tail);
                log::error!(
                        "openbitfun-rustdesk host ({}) failed before ready: err={} status={:?} stderr={}",
                        bin.executable.display(),
                        err,
                        status.map(|s| s.to_string()),
                        if detail.is_empty() { "<empty>" } else { &detail }
                    );
                if detail.is_empty() {
                    return Err(err);
                }
                return Err(format!("{err}: {detail}"));
            }
        };

        // Determine which local port and Link transport to expose:
        // - Mobile/Browser (`host_viewer: true`): expose host-side Web Viewer HTTP+WS over Link TCP.
        // - Desktop (`host_viewer: false`): expose RustDesk native KCP-over-UDP over Link UDP.
        let local_target_port = if request.host_viewer {
            primary_port
        } else {
            match rustdesk_udp_local_port {
                Some(p) => p,
                None => {
                    drop(stdin);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(
                        "rustdesk_udp_unavailable: sidecar binary does not expose KCP UDP port; reinstall remote desktop runtime"
                            .to_string(),
                    );
                }
            }
        };

        let (tunnel, exposed_port, route_tier) = if let Some(link) = link {
            let tunnel_res = if request.host_viewer {
                HostViewerTcpTunnel::start(Arc::clone(&link), virtual_port, local_target_port)
                    .await
                    .map(HostTunnel::Tcp)
                    .map_err(|e| format!("link_tunnel_failed: {e}"))
            } else {
                HostViewerUdpTunnel::start(Arc::clone(&link), virtual_port, local_target_port)
                    .await
                    .map(HostTunnel::Udp)
                    .map_err(|e| format!("link_udp_tunnel_failed: {e}"))
            };
            let tunnel = match tunnel_res {
                Ok(t) => t,
                Err(err) => {
                    drop(stdin);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(err);
                }
            };
            let route = match request.controller_device_id.as_deref() {
                Some(dev_id) => link.peer_route(dev_id),
                None => None,
            };
            (
                Some(tunnel),
                virtual_port,
                route_tier_from_mesh(route.as_ref()),
            )
        } else {
            // Same-host loopback mode (no Link tunnel required).
            (None, local_target_port, RemoteDesktopRouteTier::DirectLan)
        };

        let telemetry = Arc::new(RwLock::new(SidecarTelemetry::default()));
        let displays = Arc::new(RwLock::new((0u32, Vec::<RemoteDesktopDisplayInfo>::new())));
        let telemetry_bg = Arc::clone(&telemetry);
        let displays_bg = Arc::clone(&displays);
        let watcher = tokio::spawn(async move {
            while let Ok(Some(raw)) = reader.next_line().await {
                if let Ok(evt) = serde_json::from_str::<SidecarEvent>(&raw) {
                    match evt {
                        SidecarEvent::Stats { stats } => {
                            if let Ok(mut t) = telemetry_bg.write() {
                                *t = stats;
                            }
                        }
                        SidecarEvent::Layout { active, displays } => {
                            if let Ok(mut d) = displays_bg.write() {
                                *d = (
                                    active,
                                    displays
                                        .into_iter()
                                        .map(SidecarDisplay::into_domain)
                                        .collect(),
                                );
                            }
                        }
                        SidecarEvent::Error { code } => {
                            log::warn!("openbitfun-rustdesk host reported error: {code}");
                        }
                        _ => {}
                    }
                }
            }
        });

        let session_id = format!("rd-{}", Uuid::new_v4().simple());
        let started_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let controller_name = request
            .controller_name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Remote Device".to_string());

        let active_session = ActiveHostSession {
            session_id: session_id.clone(),
            virtual_port,
            controller_name,
            controller_device_id: request.controller_device_id.clone(),
            controller_peer_id,
            view_only: request.config.view_only,
            started_at_ms,
            child,
            stdin: Some(stdin),
            tunnel,
            watcher: watcher.abort_handle(),
            telemetry,
            displays,
        };

        self.registry
            .track(active_session, watcher, Arc::clone(&self.permission_check))
            .await;

        let codecs: Vec<RemoteDesktopCodec> = wire_codecs
            .iter()
            .filter_map(|c| RemoteDesktopCodec::from_wire(c))
            .collect();
        let codecs = if codecs.is_empty() {
            default_codecs(hevc)
        } else {
            codecs
        };
        let negotiated_codec = if codecs.contains(&request.config.codec) {
            request.config.codec
        } else {
            codecs.first().copied().unwrap_or(RemoteDesktopCodec::Vp9)
        };

        let capabilities = RemoteDesktopCapabilities {
            supported: true,
            remote_control_allowed,
            permissions_granted: true,
            screen_recording_granted: true,
            input_control_granted: !request.config.view_only,
            permission_reason: None,
            platform: host_platform().to_string(),
            codecs,
            supports_444: false,
            supports_audio: true,
            supports_clipboard: !request.config.view_only,
            mobile_clipboard_limits: None,
            supports_virtual_display: false,
            supports_privacy_screen: false,
            supports_link_udp: true,
            displays: Vec::new(),
            active_sessions: 1,
            engine: "rustdesk".to_string(),
            sunshine_installed: false,
            moonlight_installed: false,
            rustdesk_installed: true,
            supports_host_viewer: true,
            supports_glass_link: false,
            supports_rustdesk_link: true,
            supports_file_transfer: !request.config.view_only,
            supports_lock_and_disconnect: self.unlock.supports_lock(),
            allow_unlock_device: self.unlock.can_unlock().await,
            screen_locked: self.unlock.is_screen_locked(),
        };

        Ok(RemoteDesktopOpenResponse {
            session_id,
            transport_mode: RemoteDesktopTransportMode::RustdeskLink,
            sunshine_base_port: None,
            host_viewer_port: Some(exposed_port),
            host_viewer_path: if request.host_viewer {
                Some(format!("/#v2.{token}"))
            } else {
                None
            },
            rustdesk_port: if request.host_viewer {
                None
            } else {
                Some(exposed_port)
            },
            rustdesk_token: if request.host_viewer {
                None
            } else {
                Some(token)
            },
            clipboard_port: None,
            clipboard_token: None,
            unlocked_automatically,
            codec: negotiated_codec,
            chroma_444: false,
            active_display: None,
            displays: Vec::new(),
            route_tier,
            capabilities,
        })
    }

    /// Handles control RPCs (live stats, explicit unlock, explicit lock-and-disconnect).
    pub async fn control_session(
        &self,
        request: RemoteDesktopControlRequest,
        remote_control_allowed: bool,
        link_provider: Option<&dyn LinkProvider>,
    ) -> Result<RemoteDesktopControlResponse, String> {
        if !remote_control_allowed || !(self.permission_check)() {
            return Err("remote_control_disabled".to_string());
        }

        match request.control {
            RemoteDesktopControlAction::GetStats => {
                let (telemetry, displays, controller_device_id) = {
                    let guard = self.registry.sessions.lock().await;
                    let session = guard
                        .get(&request.session_id)
                        .ok_or_else(|| "remote_desktop_session_not_found".to_string())?;
                    (
                        session
                            .telemetry
                            .read()
                            .map(|t| t.clone())
                            .unwrap_or_default(),
                        session
                            .displays
                            .read()
                            .map(|d| d.clone())
                            .unwrap_or_default(),
                        session.controller_device_id.clone(),
                    )
                };
                let route_tier = match (link_provider.and_then(|p| p.link()), controller_device_id)
                {
                    (Some(link), Some(dev_id)) => {
                        let route = link.peer_route(&dev_id);
                        route_tier_from_mesh(route.as_ref())
                    }
                    _ => RemoteDesktopRouteTier::DirectLan,
                };
                let active_display = displays
                    .1
                    .get(displays.0 as usize)
                    .or_else(|| displays.1.first())
                    .cloned();
                let codec = RemoteDesktopCodec::from_wire(&telemetry.codec)
                    .unwrap_or(RemoteDesktopCodec::Vp9);
                Ok(RemoteDesktopControlResponse {
                    ok: true,
                    active_display,
                    displays: if displays.1.is_empty() {
                        None
                    } else {
                        Some(displays.1)
                    },
                    stats: Some(RemoteDesktopStats {
                        fps: telemetry.fps,
                        bitrate_kbps: telemetry.bitrate_kbps,
                        rtt_ms: telemetry.rtt_ms,
                        packet_loss_pct: 0.0,
                        codec,
                        chroma_444: false,
                        width: telemetry.width,
                        height: telemetry.height,
                        route_tier,
                        transport_mode: RemoteDesktopTransportMode::RustdeskLink,
                        hardware_encoder: Some(telemetry.hardware_encoder),
                        encode_ms: telemetry.encode_ms,
                        decode_ms: telemetry.decode_ms,
                        frames_encoded: telemetry.frames_encoded,
                        frames_presented: telemetry.frames_presented,
                        frames_dropped: telemetry.frames_dropped,
                        target_kbps: telemetry.target_kbps,
                        frames_skipped_idle: 0,
                        secure_desktop_active: self.unlock.is_screen_locked(),
                        audio_enabled: telemetry.audio,
                        privacy_screen_active: false,
                    }),
                    ..Default::default()
                })
            }
            RemoteDesktopControlAction::Unlock => {
                let view_only = {
                    let guard = self.registry.sessions.lock().await;
                    guard
                        .get(&request.session_id)
                        .ok_or_else(|| "remote_desktop_session_not_found".to_string())?
                        .view_only
                };
                if view_only {
                    return Err("view_only_session".to_string());
                }
                let check = Arc::clone(&self.permission_check);
                let unlocked = self
                    .unlock
                    .unlock_guarded(false, move || remote_control_allowed && check())
                    .await?;
                Ok(RemoteDesktopControlResponse {
                    ok: true,
                    notice: Some(if unlocked {
                        "unlocked".to_string()
                    } else {
                        "already_unlocked".to_string()
                    }),
                    ..Default::default()
                })
            }
            RemoteDesktopControlAction::LockAndDisconnect => {
                let session = {
                    let mut guard = self.registry.sessions.lock().await;
                    let removed = guard
                        .remove(&request.session_id)
                        .ok_or_else(|| "remote_desktop_session_not_found".to_string())?;
                    if removed.view_only {
                        guard.insert(request.session_id.clone(), removed);
                        return Err("view_only_session".to_string());
                    }
                    self.registry.update_status_cache(&guard);
                    removed
                };
                self.registry.emit_indicator(remote_control_allowed);
                session.shutdown().await;
                let check = Arc::clone(&self.permission_check);
                self.unlock
                    .lock_current(move || remote_control_allowed && check())
                    .await?;
                Ok(RemoteDesktopControlResponse {
                    ok: true,
                    notice: Some("locked".to_string()),
                    ..Default::default()
                })
            }
            // Clipboard & file transfers are handled natively inside RustDesk's encrypted session.
            RemoteDesktopControlAction::SubmitPairPin { .. }
            | RemoteDesktopControlAction::ClipboardCursor
            | RemoteDesktopControlAction::GetClipboard { .. }
            | RemoteDesktopControlAction::SetClipboard { .. }
            | RemoteDesktopControlAction::SetClipboardSync { .. }
            | RemoteDesktopControlAction::FileTransfer { .. } => Err(
                "unsupported_in_rustdesk_mode: handled natively by RustDesk session".to_string(),
            ),
        }
    }

    pub async fn close_session(
        &self,
        request: RemoteDesktopCloseRequest,
        remote_control_allowed: bool,
    ) -> RemoteDesktopCloseResponse {
        self.registry
            .close(&request.session_id, remote_control_allowed)
            .await
    }

    pub async fn close_all(&self, remote_control_allowed: bool) {
        let drained: Vec<ActiveHostSession> = {
            let mut guard = self.registry.sessions.lock().await;
            let list = guard.drain().map(|(_, v)| v).collect();
            self.registry.update_status_cache(&guard);
            list
        };
        self.registry.emit_indicator(remote_control_allowed);
        for session in drained {
            session.shutdown().await;
        }
    }
}

/// Local-only OS permission check/request invoked from Device Settings on this machine.
pub async fn local_setup(
    allowed: bool,
    action: RemoteDesktopSetupAction,
) -> Result<RemoteDesktopLocalSetupStatus, String> {
    if !allowed {
        return Err("remote_control_disabled".to_string());
    }
    let (req_screen, req_input) = match action {
        RemoteDesktopSetupAction::Check => (false, false),
        RemoteDesktopSetupAction::RequestScreen => (true, false),
        RemoteDesktopSetupAction::RequestInput => (false, true),
    };
    let probe = run_sidecar_probe(req_screen, req_input).await?;
    if probe.portal {
        return Ok(RemoteDesktopLocalSetupStatus::PortalConsent);
    }
    if !probe.screen {
        return Ok(RemoteDesktopLocalSetupStatus::NeedsScreen);
    }
    if !probe.input {
        return Ok(RemoteDesktopLocalSetupStatus::NeedsInput);
    }
    Ok(RemoteDesktopLocalSetupStatus::Ready)
}

async fn run_sidecar_probe(
    request_screen: bool,
    request_input: bool,
) -> Result<SidecarProbe, String> {
    let bin = find_rustdesk_binary().ok_or_else(|| "rustdesk_not_installed".to_string())?;
    let mut cmd = create_tokio_command(&bin.executable);
    cmd.arg("--probe").current_dir(&bin.work_dir);
    if request_screen {
        cmd.arg("--request-screen");
    }
    if request_input {
        cmd.arg("--request-input");
    }
    let out = tokio::time::timeout(PROBE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            log::warn!(
                "openbitfun-rustdesk probe ({}) timed out after {:?}",
                bin.executable.display(),
                PROBE_TIMEOUT
            );
            "rustdesk_probe_timeout".to_string()
        })?
        .map_err(|e| {
            log::warn!(
                "openbitfun-rustdesk probe ({}) failed to spawn: {}",
                bin.executable.display(),
                e
            );
            format!("rustdesk_probe_failed: {e}")
        })?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let summary: String = stderr
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" | ")
            .chars()
            .take(300)
            .collect();
        log::warn!(
            "openbitfun-rustdesk probe ({}) exited with status={}: {}",
            bin.executable.display(),
            out.status,
            if summary.is_empty() {
                "<empty stderr>"
            } else {
                &summary
            }
        );
        return Err(if summary.is_empty() {
            format!("rustdesk_probe_failed: status={}", out.status)
        } else {
            format!("rustdesk_probe_failed: status={} ({summary})", out.status)
        });
    }
    let parsed: SidecarProbe = serde_json::from_slice(&out.stdout).map_err(|e| {
        log::warn!(
            "openbitfun-rustdesk probe ({}) returned invalid JSON: {}",
            bin.executable.display(),
            e
        );
        format!("rustdesk_probe_invalid_json: {e}")
    })?;
    if parsed.protocol != SIDECAR_PROTOCOL {
        return Err("rustdesk_protocol_mismatch".to_string());
    }
    Ok(parsed)
}

fn spawn_stderr_collector(stderr: Option<ChildStderr>) -> Arc<StdMutex<VecDeque<String>>> {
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
            log::warn!("openbitfun-rustdesk host stderr: {clipped}");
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

fn default_codecs(hevc: bool) -> Vec<RemoteDesktopCodec> {
    let mut list = Vec::with_capacity(6);
    if hevc {
        list.push(RemoteDesktopCodec::Hevc);
    }
    list.push(RemoteDesktopCodec::H264);
    list.push(RemoteDesktopCodec::Vp9);
    list.push(RemoteDesktopCodec::Vp8);
    list.push(RemoteDesktopCodec::Av1);
    list.push(RemoteDesktopCodec::Jpeg);
    list
}

fn host_platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::unlock::ScreenState;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn inspect_reports_rustdesk_engine_and_cross_platform_codecs() {
        let mgr = RemoteDesktopHostManager::new();
        let caps = mgr.inspect(true, false).await;
        if find_rustdesk_binary().is_some() {
            assert!(caps.supported);
            assert!(caps.rustdesk_installed);
            assert!(caps.supports_rustdesk_link);
            assert!(caps.supports_host_viewer);
            assert!(caps.supports_file_transfer);
            assert_eq!(caps.engine, "rustdesk");
            assert!(caps.codecs.contains(&RemoteDesktopCodec::Vp9));
            assert!(caps.codecs.contains(&RemoteDesktopCodec::Vp8));
            assert!(caps.codecs.contains(&RemoteDesktopCodec::Av1));
            assert!(caps.codecs.contains(&RemoteDesktopCodec::Jpeg));
        }
    }

    #[tokio::test]
    async fn open_rejects_when_remote_control_disabled() {
        let mgr = RemoteDesktopHostManager::new();
        let err = mgr
            .open_session(RemoteDesktopOpenRequest::default(), false, None)
            .await
            .unwrap_err();
        assert!(err.starts_with("remote_control_disabled"));
    }

    #[tokio::test]
    async fn open_rejects_locked_host_when_auto_unlock_disabled_or_view_only() {
        let tmp = tempfile::tempdir().unwrap();
        let mut unlock = RemoteUnlockManager::with_dir(tmp.path().to_path_buf());
        let locked = Arc::new(AtomicBool::new(true));
        let locked_c = Arc::clone(&locked);
        unlock.screen_override = Some(Arc::new(move || {
            if locked_c.load(Ordering::Relaxed) {
                ScreenState::Locked
            } else {
                ScreenState::Available
            }
        }));
        let mgr = RemoteDesktopHostManager::with_unlock(Arc::new(unlock), || true);

        let err = mgr
            .open_session(RemoteDesktopOpenRequest::default(), true, None)
            .await
            .unwrap_err();
        assert!(err.starts_with("unlock_disabled"), "unexpected err: {err}");

        let mut req = RemoteDesktopOpenRequest::default();
        req.config.view_only = true;
        let err_vo = mgr.open_session(req, true, None).await.unwrap_err();
        assert!(
            err_vo.starts_with("unlock_disabled"),
            "view_only must never unlock: {err_vo}"
        );
    }

    #[cfg(unix)]
    mod lifecycle {
        use super::*;
        use tokio::net::{TcpListener, TcpStream};
        use tokio::time::{sleep, timeout};

        // Real forwarding and a child that exits on stdin EOF, without starting capture.
        async fn fixture(
            sessions: &Arc<HostSessions>,
            id: &str,
            grace: Duration,
        ) -> (std::net::SocketAddr, TcpListener) {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let tunnel =
                HostViewerTcpTunnel::loopback(listener, server.local_addr().unwrap().port(), grace);
            let mut child = create_tokio_command("cat")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let stdout = child.stdout.take().unwrap();
            let watcher = tokio::spawn(async move {
                let _ = BufReader::new(stdout).lines().next_line().await;
            });
            let session = ActiveHostSession {
                session_id: id.to_string(),
                virtual_port: address.port(),
                controller_name: "phone".into(),
                controller_device_id: Some("phone-1".into()),
                controller_peer_id: Some(7),
                view_only: true,
                started_at_ms: 0,
                stdin: child.stdin.take(),
                child,
                tunnel: Some(HostTunnel::Tcp(tunnel)),
                watcher: watcher.abort_handle(),
                telemetry: Arc::default(),
                displays: Arc::default(),
            };
            sessions.track(session, watcher, Arc::new(|| true)).await;
            (address, server)
        }

        async fn wait_empty(sessions: &HostSessions) {
            timeout(Duration::from_secs(3), async {
                while !sessions.host_status(true).active_sessions.is_empty() {
                    sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("host still lists an abandoned viewer");
        }

        #[tokio::test]
        async fn abandoned_start_and_child_exit_release_the_session() {
            let sessions = Arc::new(HostSessions::default());
            let (addr, _server) = fixture(&sessions, "pending", Duration::from_millis(100)).await;
            sessions.retire_abandoned("phone-1", None, true).await;
            assert_eq!(sessions.host_status(true).active_sessions.len(), 1);
            wait_empty(&sessions).await;
            assert!(TcpStream::connect(addr).await.is_err());
            let _second = fixture(&sessions, "exited", Duration::from_secs(60)).await;
            sessions
                .sessions
                .lock()
                .await
                .get_mut("exited")
                .unwrap()
                .child
                .start_kill()
                .unwrap();
            wait_empty(&sessions).await;
            assert!(!sessions.close("exited", true).await.closed);
        }

        #[tokio::test]
        async fn only_last_disconnect_starts_expiry_and_reconnect_cancels_it() {
            timeout(Duration::from_secs(4), async {
                let sessions = Arc::new(HostSessions::default());
                let grace = Duration::from_millis(150);
                let (addr, server) = fixture(&sessions, "rd", grace).await;
                let stream = TcpStream::connect(addr).await.unwrap();
                let viewer = server.accept().await.unwrap();
                let asset = TcpStream::connect(addr).await.unwrap();
                drop(server.accept().await.unwrap());
                drop(asset);
                sleep(grace * 2).await;
                sessions.retire_abandoned("phone-1", None, true).await;
                assert_eq!(sessions.host_status(true).active_sessions.len(), 1);
                drop((stream, viewer));
                sleep(Duration::from_millis(30)).await;
                let retry = TcpStream::connect(addr).await.unwrap();
                let second = server.accept().await.unwrap();
                sleep(grace * 2).await;
                assert_eq!(sessions.host_status(true).active_sessions.len(), 1);
                drop((retry, second));
                wait_empty(&sessions).await;
                assert!(TcpStream::connect(addr).await.is_err());
            })
            .await
            .unwrap();
        }

        #[tokio::test]
        async fn restart_replaces_half_open_tcp_only_after_a_confirmed_peer_change() {
            let sessions = Arc::new(HostSessions::default());
            let (addr, server) = fixture(&sessions, "rd", Duration::from_secs(60)).await;
            let _stream = TcpStream::connect(addr).await.unwrap();
            let _viewer = timeout(Duration::from_secs(2), server.accept())
                .await
                .unwrap()
                .unwrap();
            sessions.retire_abandoned("phone-2", Some(8), true).await;
            sessions.retire_abandoned("phone-1", None, true).await;
            sessions.retire_abandoned("phone-1", Some(7), true).await;
            assert_eq!(sessions.host_status(true).active_sessions.len(), 1);
            // No EOF from either side of the old stream.
            sessions.retire_abandoned("phone-1", Some(8), true).await;
            assert!(sessions.host_status(true).active_sessions.is_empty());
            assert!(TcpStream::connect(addr).await.is_err());
        }

        #[tokio::test]
        async fn reopen_only_replaces_a_detached_viewer_from_the_same_device() {
            let sessions = Arc::new(HostSessions::default());
            let (addr, server) = fixture(&sessions, "rd", Duration::from_secs(60)).await;
            let stream = TcpStream::connect(addr).await.unwrap();
            drop(
                timeout(Duration::from_secs(2), server.accept())
                    .await
                    .unwrap()
                    .unwrap(),
            );
            drop(stream);
            sleep(Duration::from_millis(50)).await;
            sessions.retire_abandoned("phone-2", None, true).await;
            assert_eq!(sessions.host_status(true).active_sessions.len(), 1);
            sessions.retire_abandoned("phone-1", None, true).await;
            assert!(sessions.host_status(true).active_sessions.is_empty());
            assert!(TcpStream::connect(addr).await.is_err());
        }
    }
}
