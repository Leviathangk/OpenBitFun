[中文](AGENTS-CN.md) | **English**

# Remote Desktop Service (`openbitfun-remote-desktop`)

Layer: **Services** (`src/crates/services/remote-desktop`).

## Ownership

- **Host supervision** (`host`, feature `host`). Authorize the active user session, enforce `remote_control_allowed` and "Allow remote desktop control" (at open and for as long as the session lasts), auto-unlock before session start (`!view_only`), run the external `openbitfun-rustdesk --host` sidecar over stdin/stdout JSON (`host_process`: a child process on macOS/Linux, the LocalSystem service on Windows), expose either its raw RustDesk server port (Desktop controller) or host-rendered Web Viewer (Mobile/Browser controller) over OpenBitFun Link (`tunnel`, `ports`), and clean up all resources on revocation or disconnect.
- **Controller viewer** (`viewer`, `viewer_tunnel`, feature `viewer`). Bind a local loopback `ViewerTunnel` to a specific target device over OpenBitFun Link, and prefer launching the native `openbitfun-rd` Flutter desktop client (`Contents/Helpers/openbitfun-rd.app/Contents/MacOS/openbitfun-rd`, `client/openbitfun-rd.app/Contents/MacOS/openbitfun-rd`, `client/openbitfun-rd.exe`, `client/openbitfun-rd`) directly into a single-session OS window (`OPENBITFUN_RUSTDESK_SESSION=1`, forwarding theme, locale, and localized window title plus connection/one-time password strictly via process environment, watching piped stdin and process exit to tear down the tunnel and notify OpenBitFun). When the native Flutter client is not staged locally, fall back to the host-rendered Web Viewer over Link (keeping loopback bearer tokens strictly in the URL fragment `/#v2.<64-hex>` and never logged).
- **Sidecar discovery** (`binaries`). Locate the standalone AGPL-3.0 `openbitfun-rustdesk` host binary and native RustDesk Flutter desktop client (`OPENBITFUN_RUSTDESK_CLIENT_BIN` / `OPENBITFUN_RUSTDESK_BIN`, bundled app/CLI resources, `~/.openbitfun/remote-desktop/rustdesk`, sibling fork checkout in debug builds). OpenBitFun never links AGPL source or crates directly.
- **Access and unlock** (`unlock`). "Allow remote desktop control" is the only permission for desktop sessions, view-only ones included. It is off by default and turned on locally with the OS password. Do not add a second switch for unlock or elevated windows. A password the OS rejects pauses automatic unlock only. Keep credentials encrypted locally and out of transport, logs, and media processes. Validate the active OS session again after unlock. Existing marker and credential file names stay readable.
- **System service** (`system_service`). Unlocks the screen and, on Windows, starts the desktop host as LocalSystem for accounts an administrator approved (`desktop-users`, one UAC prompt). Both executables run from a protected directory. No privileged helper may launch a client-supplied process: requests carry no path, argument, or environment. Files, clipboard, and terminals belong to the signed-in user's companion process, never to the SYSTEM host. The Windows CLI package ships the service inside `resources/openbitfun-rustdesk/` (`stream_package_files`, kept in sync with `scripts/remote-desktop-package.mjs`).

## Boundaries

- Must not depend on `assembly/core`, interface crates, app crates, or UI source.
- Non-interactive child processes must go through `openbitfun_services_core::process_manager::create_tokio_command`.
- Never import or link AGPL RustDesk crates into this crate; communicate with `openbitfun-rustdesk` only over OS process pipes and loopback TCP.

## Verification

```bash
cargo test -p openbitfun-remote-desktop --features host,viewer --lib
# Windows code from another OS (type check only):
cargo xwin clippy --target x86_64-pc-windows-msvc -p openbitfun-remote-desktop --features host,viewer --all-targets
```
