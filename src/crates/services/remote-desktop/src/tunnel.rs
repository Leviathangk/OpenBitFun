//! Host-side Link virtual TCP -> `127.0.0.1:<local_target_port>` forwarder.
//!
//! Zero framing or codec inspection: forwards RustDesk's encrypted session or
//! host web viewer TCP stream untouched over OpenBitFun Link's encrypted P2P mesh.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use openbitfun_link::Link;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;

const BIND_TIMEOUT: Duration = Duration::from_secs(8);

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
                                            64 * 1024,
                                            16 * 1024,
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
