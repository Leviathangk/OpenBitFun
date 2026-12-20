[中文](AGENTS-CN.md) | **English**

# Remote Desktop Service (`openbitfun-remote-desktop`)

Layer: **Services** (`src/crates/services/remote-desktop`).

## Ownership

- **Host supervision** (`host`, feature `host`). Authorize the active user session, enforce `remote_control_allowed`, perform opt-in auto-unlock before session start (`!view_only`), spawn the external `openbitfun-rustdesk --host` sidecar over stdin/stdout JSON, expose either its raw RustDesk server port (Desktop controller) or host-rendered Web Viewer (Mobile/Browser controller) over OpenBitFun Link (`tunnel`, `ports`), and clean up all resources on lock, revocation, or disconnect.
- **Controller viewer** (`viewer`, `viewer_tunnel`, feature `viewer`). Bind a local loopback `ViewerTunnel` to a specific target device over OpenBitFun Link, spawn local `openbitfun-rustdesk --viewer` for full native RustDesk UX (OS-to-OS bidirectional clipboard, RustDesk FileManager, audio, multi-codec WebCodecs video), and keep session bearer tokens strictly in the URL fragment (`/#v2.<64-hex>`) and initial WebSocket handshake (never logged).
- **Sidecar discovery** (`binaries`). Locate the standalone AGPL-3.0 `openbitfun-rustdesk` binary (`OPENBITFUN_RUSTDESK_BIN`, bundled app/CLI resources, `~/.openbitfun/remote-desktop/rustdesk`, sibling fork checkout in debug builds). OpenBitFun never links AGPL source or crates directly.
- **Unlock** (`unlock`, `system_service`). Local opt-in only. Keep credentials encrypted locally and out of transport, logs, and media processes. Validate the active OS session again after unlock. No privileged helper may launch a client-supplied process.

## Boundaries

- Must not depend on `assembly/core`, interface crates, app crates, or UI source.
- Non-interactive child processes must go through `openbitfun_services_core::process_manager::create_tokio_command`.
- Never import or link AGPL RustDesk crates into this crate; communicate with `openbitfun-rustdesk` only over OS process pipes and loopback TCP.

## Verification

```bash
cargo test -p openbitfun-remote-desktop --features host,viewer --lib
```
