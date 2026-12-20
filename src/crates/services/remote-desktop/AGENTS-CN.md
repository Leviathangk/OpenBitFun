**中文** | [English](AGENTS.md)

# 远程桌面服务（`openbitfun-remote-desktop`）

所属分层：**服务实现层（Services）**（`src/crates/services/remote-desktop`）。

## 职责归属

- **被控端监管**（`host`，特性 `host`）。核验活动用户会话与 `remote_control_allowed`，在交互会话（`!view_only`）启动前按本地设置执行自动解锁，通过 stdin/stdout JSON 监管外部 `openbitfun-rustdesk --host` sidecar，经 OpenBitFun Link（`tunnel`、`ports`）按需暴露 RustDesk 服务端端口（桌面控制端）或托管 Web Viewer（移动端控制端），并在锁屏、撤权或断开时回收全部资源。
- **控制端查看器**（`viewer`、`viewer_tunnel`，特性 `viewer`）。经 OpenBitFun Link 建立绑定目标设备的本地回环 `ViewerTunnel`，拉起本地 `openbitfun-rustdesk --viewer` 提供完整原生 RustDesk 体验（OS 级双向剪贴板、RustDesk 文件管理、音频与多编解码 WebCodecs 视频），会话令牌仅放在 URL 片段（`/#v2.<64-hex>`）与首条 WebSocket 握手中且禁止写入日志。
- **Sidecar 发现**（`binaries`）。按顺序查找独立 AGPL-3.0 `openbitfun-rustdesk` 二进制（`OPENBITFUN_RUSTDESK_BIN`、应用/CLI 打包资源、`~/.openbitfun/remote-desktop/rustdesk`、调试构建下的同级 fork 产物）。OpenBitFun 仓库内绝不引入或链接 AGPL 源码。
- **自动解锁**（`unlock`、`system_service`）。仅允许本地明确启用；凭据仅保存在本地加密存储，不得进入传输链路、日志或媒体进程；解锁后复核活动系统会话；提权辅助服务不得启动由客户端指定的进程。

## 边界约束

- 不得依赖 `assembly/core`、interface crate、应用层 crate 或 UI 源码。
- 所有非交互式子进程必须经 `openbitfun_services_core::process_manager::create_tokio_command` 启动。
- 禁止在本 crate 中直接引用或链接 AGPL RustDesk 代码；与 `openbitfun-rustdesk` 仅通过进程管道与本地回环 TCP 交互。

## 验证命令

```bash
cargo test -p openbitfun-remote-desktop --features host,viewer --lib
```
