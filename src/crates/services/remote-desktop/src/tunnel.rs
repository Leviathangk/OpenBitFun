//! Host-side Link virtual TCP and UDP forwarders to local `127.0.0.1` ports.
//!
//! Zero framing or codec inspection:
//! - [`HostViewerUdpTunnel`]: forwards native desktop RustDesk KCP-over-UDP datagrams
//!   over [`openbitfun_link::LinkUdpSocket`] so WAN packet loss is recovered by RustDesk's
//!   native KCP + EasyTier UDP FEC without userspace-TCP head-of-line blocking.
//! - [`HostViewerTcpTunnel`]: forwards the host Web Viewer HTTP+WS TCP stream (used by
//!   mobile and browser controllers) untouched over OpenBitFun Link.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openbitfun_link::{enlarge_udp_buffers, Link};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio::task::JoinHandle;

const BIND_TIMEOUT: Duration = Duration::from_secs(8);
const UDP_BUF_SIZE: usize = 2048;
const MAX_UDP_PEERS: usize = 16;
const UDP_PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(90);
const UDP_REAP_INTERVAL: Duration = Duration::from_secs(15);

/// Exposes one loopback TCP port on the controlled host over an OpenBitFun Link virtual TCP port.
pub struct HostViewerTcpTunnel {
    local_target_port: u16,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl HostViewerTcpTunnel {
    pub async fn start(
        link: Arc<Link>,
        virtual_port: u16,
        local_target_port: u16,
    ) -> Result<Self, String> {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let mut listener = link.bind_tcp(virtual_port, BIND_TIMEOUT).await?;
        let task = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = listener.accept() => res,
                };
                match accepted {
                    Ok(mut link_stream) => {
                        let mut conn_rx = shutdown_rx.clone();
                        tokio::spawn(async move {
                            match TcpStream::connect((Ipv4Addr::LOCALHOST, local_target_port)).await
                            {
                                Ok(mut local) => {
                                    let _ = local.set_nodelay(true);
                                    tokio::select! {
                                        biased;
                                        _ = conn_rx.changed() => {}
                                        _ = tokio::io::copy_bidirectional_with_sizes(
                                            &mut link_stream,
                                            &mut local,
                                            16 * 1024,
                                            64 * 1024,
                                        ) => {}
                                    }
                                }
                                Err(err) => {
                                    log::debug!(
                                        "Host RustDesk TCP connect 127.0.0.1:{local_target_port} failed: {err}"
                                    );
                                }
                            }
                        });
                    }
                    Err(err) => {
                        log::debug!("Host RustDesk Link TCP accept on {virtual_port} ended: {err}");
                        break;
                    }
                }
            }
        });
        Ok(Self {
            local_target_port,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub fn local_target_port(&self) -> u16 {
        self.local_target_port
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = t.await;
        }
    }
}

impl Drop for HostViewerTcpTunnel {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}

struct PeerUdpRelay {
    local_udp: Arc<UdpSocket>,
    last_seen_ms: Arc<AtomicU64>,
    reply_task: JoinHandle<()>,
}

impl Drop for PeerUdpRelay {
    fn drop(&mut self) {
        self.reply_task.abort();
    }
}

/// Windows WinSock delivers `WSAECONNRESET` (10054) to UDP `recv`/`recv_from`
/// whenever a previous datagram hit a closed loopback peer (e.g. after closing a
/// file-transfer sub-window). Treat transient datagram errors as non-fatal so the
/// tunnel keeps serving active flows.
pub(crate) fn is_transient_udp_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::TimedOut
    )
}

/// Exposes one loopback UDP port on the controlled host (RustDesk native KCP) over an
/// OpenBitFun Link virtual UDP port (`LinkUdpSocket`), isolating each controller virtual
/// UDP flow onto its own loopback socket so concurrent desktop + file-transfer KCP streams
/// never collide.
pub struct HostViewerUdpTunnel {
    local_target_port: u16,
    shutdown_tx: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl HostViewerUdpTunnel {
    pub async fn start(
        link: Arc<Link>,
        virtual_port: u16,
        local_target_port: u16,
    ) -> Result<Self, String> {
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let link_udp = Arc::new(link.bind_udp(virtual_port, BIND_TIMEOUT).await?);
        let task = tokio::spawn(async move {
            let started = Instant::now();
            let mut peers: HashMap<SocketAddr, PeerUdpRelay> = HashMap::new();
            let mut buf = vec![0u8; UDP_BUF_SIZE];
            let mut reap = tokio::time::interval(UDP_REAP_INTERVAL);
            reap.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = reap.tick() => {
                        let now_ms = started.elapsed().as_millis() as u64;
                        let cutoff = now_ms.saturating_sub(UDP_PEER_IDLE_TIMEOUT.as_millis() as u64);
                        peers.retain(|_, relay| {
                            !relay.reply_task.is_finished()
                                && relay.last_seen_ms.load(Ordering::Relaxed) >= cutoff
                        });
                    }
                    res = link_udp.recv_from(&mut buf) => {
                        let (size, remote_addr) = match res {
                            Ok(v) => v,
                            Err(err) if is_transient_udp_error(&err) => {
                                log::debug!("Host RustDesk Link UDP transient recv error on {virtual_port}: {err}");
                                continue;
                            }
                            Err(err) => {
                                log::debug!("Host RustDesk Link UDP recv on {virtual_port} ended: {err}");
                                break;
                            }
                        };
                        let now_ms = started.elapsed().as_millis() as u64;
                        if let Some(relay) = peers.get(&remote_addr) {
                            if !relay.reply_task.is_finished() {
                                relay.last_seen_ms.store(now_ms, Ordering::Relaxed);
                                let _ = relay.local_udp.send(&buf[..size]).await;
                                continue;
                            }
                            peers.remove(&remote_addr);
                        }

                        if peers.len() >= MAX_UDP_PEERS {
                            let cutoff = now_ms.saturating_sub(UDP_PEER_IDLE_TIMEOUT.as_millis() as u64);
                            peers.retain(|_, relay| {
                                !relay.reply_task.is_finished()
                                    && relay.last_seen_ms.load(Ordering::Relaxed) >= cutoff
                            });
                            if peers.len() >= MAX_UDP_PEERS {
                                continue;
                            }
                        }

                        let local_udp = match UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await {
                            Ok(sock) => {
                                enlarge_udp_buffers(&sock);
                                sock
                            }
                            Err(err) => {
                                log::debug!("Host RustDesk loopback UDP bind failed: {err}");
                                continue;
                            }
                        };
                        if let Err(err) = local_udp
                            .connect((Ipv4Addr::LOCALHOST, local_target_port))
                            .await
                        {
                            log::debug!(
                                "Host RustDesk loopback UDP connect 127.0.0.1:{local_target_port} failed: {err}"
                            );
                            continue;
                        }
                        let local_udp = Arc::new(local_udp);
                        let last_seen_ms = Arc::new(AtomicU64::new(now_ms));

                        let reply_local = Arc::clone(&local_udp);
                        let reply_mesh = Arc::clone(&link_udp);
                        let reply_seen = Arc::clone(&last_seen_ms);
                        let mut reply_shutdown = shutdown_rx.clone();
                        let reply_task = tokio::spawn(async move {
                            let mut reply_buf = vec![0u8; UDP_BUF_SIZE];
                            loop {
                                tokio::select! {
                                    biased;
                                    _ = reply_shutdown.changed() => {
                                        if *reply_shutdown.borrow() {
                                            break;
                                        }
                                    }
                                    res = reply_local.recv(&mut reply_buf) => {
                                        let n = match res {
                                            Ok(n) => n,
                                            Err(err) if is_transient_udp_error(&err) => {
                                                log::debug!("Host RustDesk loopback UDP transient recv error: {err}");
                                                continue;
                                            }
                                            Err(err) => {
                                                log::debug!("Host RustDesk loopback UDP recv ended: {err}");
                                                break;
                                            }
                                        };
                                        reply_seen.store(
                                            started.elapsed().as_millis() as u64,
                                            Ordering::Relaxed,
                                        );
                                        if let Err(err) = reply_mesh.send_to(&reply_buf[..n], remote_addr).await {
                                            if !is_transient_udp_error(&err) {
                                                log::debug!("Host RustDesk Link UDP send_to {remote_addr} ended: {err}");
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        });

                        let _ = local_udp.send(&buf[..size]).await;
                        peers.insert(
                            remote_addr,
                            PeerUdpRelay {
                                local_udp,
                                last_seen_ms,
                                reply_task,
                            },
                        );
                    }
                }
            }
            drop(peers);
        });
        Ok(Self {
            local_target_port,
            shutdown_tx,
            task: Some(task),
        })
    }

    pub fn local_target_port(&self) -> u16 {
        self.local_target_port
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = t.await;
        }
    }
}

impl Drop for HostViewerUdpTunnel {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(t) = self.task.take() {
            t.abort();
        }
    }
}
