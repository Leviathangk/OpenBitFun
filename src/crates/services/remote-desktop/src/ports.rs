//! Virtual Link TCP port slots and Link route classification for Remote Desktop.

use openbitfun_link::MeshRoute;
use openbitfun_product_domains::remote_desktop::RemoteDesktopRouteTier;

/// Five virtual TCP slots within OpenBitFun Link's remote-desktop port allowlist
/// (`47984..=48175`), non-overlapping with legacy v1 ports.
pub(crate) const STREAM_SLOTS: [u16; 5] = [48011, 48051, 48091, 48131, 48171];

/// Legacy v1 host-viewer ports retained for tolerant mobile/browser tunnel validation.
const LEGACY_HOST_VIEWER_SLOTS: [u16; 5] = [47991, 48031, 48071, 48111, 48151];

/// Only registered remote-desktop viewer/session ports may be dialed by `ViewerTunnel`.
pub fn is_viewer_port(port: u16) -> bool {
    STREAM_SLOTS.contains(&port) || LEGACY_HOST_VIEWER_SLOTS.contains(&port)
}

/// Converts an `openbitfun-link` [`MeshRoute`] into the product domain's route tier.
pub fn route_tier_from_mesh(route: Option<&MeshRoute>) -> RemoteDesktopRouteTier {
    match route {
        Some(MeshRoute::DirectLan) => RemoteDesktopRouteTier::DirectLan,
        Some(MeshRoute::DirectIpv4) | Some(MeshRoute::DirectIpv6) => {
            RemoteDesktopRouteTier::DirectWan
        }
        Some(MeshRoute::RelayedPeer { .. }) => RemoteDesktopRouteTier::RelayedPeer,
        Some(MeshRoute::RelayedServer) => RemoteDesktopRouteTier::RelayedServer,
        None => RemoteDesktopRouteTier::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openbitfun_link::{MESH_SUNSHINE_PORT_FIRST, MESH_SUNSHINE_PORT_LAST};

    #[test]
    fn stream_slots_fit_within_link_whitelist() {
        for &slot in &STREAM_SLOTS {
            assert!((MESH_SUNSHINE_PORT_FIRST..=MESH_SUNSHINE_PORT_LAST).contains(&slot));
            assert!(is_viewer_port(slot));
        }
        assert!(!is_viewer_port(22));
        assert!(!is_viewer_port(80));
    }
}
