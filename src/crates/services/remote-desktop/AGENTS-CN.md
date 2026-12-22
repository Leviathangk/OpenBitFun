**中文** | [English](AGENTS.md)

# 远程桌面服务（`openbitfun-remote-desktop`）

所属分层：**服务实现层（Services）**（`src/crates/services/remote-desktop`）。

## 职责归属

- **被控端监管**（`host`，特性 `host`）。核验活动用户会话、`remote_control_allowed` 与「允许被远程桌面控制」（打开时检查，会话期间持续检查），在交互会话（`!view_only`）启动前执行自动解锁，通过 stdin/stdout JSON 运行外部 `openbitfun-rustdesk --host` sidecar（`host_process`：macOS/Linux 为子进程，Windows 由 LocalSystem 服务启动），经 OpenBitFun Link（`tunnel`、`ports`）按需暴露 RustDesk 服务端端口（桌面控制端）或托管 Web Viewer（移动端控制端），并在撤权或断开时回收全部资源。
- **控制端查看器**（`viewer`、`viewer_tunnel`，特性 `viewer`）。经 OpenBitFun Link 建立绑定目标设备的本地回环 `ViewerTunnel`，桌面端优先直接拉起原生 `openbitfun-rd` Flutter 桌面客户端独立 OS 窗口（`Contents/Helpers/openbitfun-rd.app/Contents/MacOS/openbitfun-rd`、`client/openbitfun-rd.app/Contents/MacOS/openbitfun-rd`、`client/openbitfun-rd.exe`、`client/openbitfun-rd`，`OPENBITFUN_RUSTDESK_SESSION=1`，通过进程环境变量透传主题、语言、本地化窗口标题及连接地址与一次性密码，并通过 stdin 管道与退出监控回收隧道和通知 OpenBitFun）；若本地未安装原生 Flutter 客户端，则回退到被控端托管 Web Viewer（回环令牌仅放在 URL 片段 `/#v2.<64-hex>` 中且禁止写入日志）。
- **Sidecar 发现**（`binaries`）。按顺序查找独立 AGPL-3.0 `openbitfun-rustdesk` 宿主程序与原生 RustDesk Flutter 桌面客户端（`OPENBITFUN_RUSTDESK_CLIENT_BIN` / `OPENBITFUN_RUSTDESK_BIN`、应用/CLI 打包资源、`~/.openbitfun/remote-desktop/rustdesk`、调试构建下的同级 fork 产物）。OpenBitFun 仓库内绝不引入或链接 AGPL 源码。
- **访问许可与解锁**（`unlock`）。「允许被远程桌面控制」是桌面会话的唯一许可，仅查看的会话也不例外；默认关闭，只能在本机输入系统密码后开启。不要为解锁或管理员窗口另加开关。系统拒绝密码时只暂停自动解锁。凭据仅保存在本地加密存储，不得进入传输链路、日志或媒体进程；解锁后复核活动系统会话；已有的标记与凭据文件名必须继续可读。
- **系统服务**（`system_service`）。负责解锁屏幕；在 Windows 上还为管理员批准过的账号（`desktop-users`，一次 UAC 确认）以 LocalSystem 启动被控端。两个可执行文件都从受保护目录运行。提权辅助服务不得启动由客户端指定的进程：请求中不含路径、参数或环境变量。文件、剪贴板和终端由已登录用户身份的伴随进程处理，不归 SYSTEM 被控端。Windows CLI 包在 `resources/openbitfun-rustdesk/` 中携带该服务（`stream_package_files`，与 `scripts/remote-desktop-package.mjs` 保持一致）。

## 边界约束

- 不得依赖 `assembly/core`、interface crate、应用层 crate 或 UI 源码。
- 所有非交互式子进程必须经 `openbitfun_services_core::process_manager::create_tokio_command` 启动。
- 禁止在本 crate 中直接引用或链接 AGPL RustDesk 代码；与 `openbitfun-rustdesk` 仅通过进程管道与本地回环 TCP 交互。

## 验证命令

```bash
cargo test -p openbitfun-remote-desktop --features host,viewer --lib
# 在其他系统上检查 Windows 代码（仅类型检查）：
cargo xwin clippy --target x86_64-pc-windows-msvc -p openbitfun-remote-desktop --features host,viewer --all-targets
```
