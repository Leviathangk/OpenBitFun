# 常见问题

了解 MIT 许可的范围、模型费用、账号要求和数据存放位置，以及升级后如何重新连接设备。

## OpenBitFun 开源吗？哪些服务可能收费？

核心代码采用 [MIT 许可](https://github.com/openBitFun/OpenBitFun/blob/main/LICENSE)。随包分发的其他组件各有[许可声明](https://github.com/openBitFun/OpenBitFun/blob/main/THIRD_PARTY_NOTICES.md)。模型供应商和托管服务各自规定使用条款。运行大型任务前，建议先核对所用模型的价格和可用额度。

## 需要注册账号或自建服务器吗？

在本机工作，或连接 SSH 主机、Docker 容器，都无需登录 OpenBitFun 账号。你仍需具备所选模型和工作区的访问权限。通过官方手机应用或[浏览器](https://super.openbitfun.com/)控制电脑时，两端都要登录同一账号。使用官方服务无需自建服务器。

## 文件和会话数据存在哪里？

会话历史保存在运行该会话的主机上，项目文件保存在所选工作区。远程客户端按需从主机读取这些内容。重要资料请另行备份。

设备之间的控制消息采用端到端加密。托管服务会处理账号、设备和路由信息。模型请求、聊天机器人消息和发布的 Pages 网页各有自己的数据传输路径，详见[连接与隐私常见问题](https://github.com/openBitFun/OpenBitFun/blob/main/src/apps/relay-server/FAQ.zh-CN.md)。

## 从 1.x 升级后，哪些数据可以沿用？

2.0 可以读取 1.x 保存的会话、工作区和设置。远程控制要求两端都使用 2.0。请先[更新两端应用](https://openbitfun.com/zh/download)，再用同一账号登录。旧版中继邀请已无法用于配对。

## 为什么在设备列表里看不到我的电脑？

检查电脑是否保持唤醒和联网，桌面端或 CLI 守护进程是否正在运行，以及是否允许本机被控制。再核对两端的登录方式。即使用的是同一个邮箱，GitHub 登录和邮箱验证码登录也会创建两个独立账号。请在两端用相同方式登录，再打开[设备列表](https://playbook.openbitfun.com/capabilities/feature.remote-connect/)。
