<div align="center">
  <img src="https://raw.githubusercontent.com/Leechael/pi-famulus/main/assets/logo.png" alt="pi-famulus" width="120" />
  <h1>pi-famulus</h1>
  <p><b>让主 agent 专注主线，其余的交出去。</b></p>
  <p><a href="https://github.com/Leechael/pi-famulus/blob/main/README.md">English</a> · 中文</p>
  <p>为 <a href="https://pi.dev">pi</a> 提供子代理、自动转后台 bash 以及后量子加密（PQC）跨会话 Mesh。由单个 Rust 守护进程统一运行 shell、monitor 与节点连接，任务结果主动唤醒 agent，无需轮询。</p>
  <p>
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md">工具</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/cli.md">CLI</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/design.md">架构</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/relay-policy.md">中继策略</a>
  </p>
  <a href="https://www.npmjs.com/package/pi-famulus"><img src="https://img.shields.io/npm/v/pi-famulus?style=flat-square" alt="npm"></a>
  <a href="https://github.com/Leechael/pi-famulus/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Leechael/pi-famulus/ci.yml?branch=main&style=flat-square&label=ci" alt="CI"></a>
  <a href="https://github.com/Leechael/pi-famulus/stargazers"><img src="https://img.shields.io/github/stars/Leechael/pi-famulus?style=flat-square" alt="Stars"></a>
  <a href="https://github.com/Leechael/pi-famulus/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square" alt="License"></a>
  <a href="https://github.com/Leechael/pi-famulus/commits"><img src="https://img.shields.io/github/commit-activity/m/Leechael/pi-famulus?style=flat-square" alt="Commits"></a>
  <a href="https://x.com/leechael"><img src="https://img.shields.io/badge/follow-leechael-red?style=flat-square&logo=x" alt="X"></a>
</div>

## 安装与快速开始

```bash
pi install npm:pi-famulus
```

需要 pi 1.0.0 及以上版本。Linux、macOS（13+）和 Windows（`x64` / `arm64`）的原生 Rust 守护进程二进制作为可选依赖随包发布，请保持开启可选依赖。请勿与 `pi-subagents` 或 `pi-background-tasks` 同时安装（见[包冲突说明](https://github.com/Leechael/pi-famulus/blob/main/docs/development.md#conflicts-with-other-packages)）。

```bash
pi-famulus top     # 实时 TUI 面板（会话、任务、子代理、Mesh 与 Relay 延迟）
pi-famulus serve   # 启动或查看整机 Rust 守护进程
```

- **自动转后台 `bash`**：运行超过 20 秒的命令自动转入后台，退出时结果唤醒 agent。
- **子代理（Subagents）**：并行或串行（`chain`）运行 `pi --mode rpc` 工作进程，子代理内 `bash` 仅前台运行，支持卡死自动恢复与超时唤醒。
- **TUI 命令**：`/tasks`（实时列表，`ctrl+x` 停止）、`/reply <child> <text>`、`/attach <id>`、`/famulus`、`/rename`。

在 print 与 JSON 模式（`pi -p`）下，扩展不使用守护进程：`bash` 在前台运行，没有后台任务和 monitor，`subagent` 调用等到子代理全部结束才返回。

## Mesh 与 Relay

pi-famulus 通过 mTLS 点对点 Mesh 跨机器连接 pi 会话，并支持可选的 Relay 转发。

- **零配置局域网与 Relay**：开箱即用的局域网自动发现与自动组网。使用以下命令管理集群与中继：
  - `pi-famulus mesh init` / `pi-famulus mesh invite` / `pi-famulus mesh join <token>` / `pi-famulus mesh status`
  - `pi-famulus relay serve` 与 `pi-famulus mesh relay set <url> --pin <hex>`
- **后量子安全（PQC）**：
  - **传输层**：Mesh 与 Relay 的 TLS 1.3 链路默认使用纯 Rust 混合密钥交换 `X25519MLKEM768`（自动兼容回退至 `X25519`）。
  - **Relay 端到端加密（E2EE）**：使用 `X-Wing`（`SUITE_ID = 0x0002`）保护 Relay E2EE prekey 与加密信封。
- **实时可观测性（`pi-famulus top`）**：**Network** 标签页实时展示每个 peer 与 relay 的 WebSocket Ping/Pong RTT 延迟（`<1ms`，按 `ms` 分色显示）及协商后的 TLS 密钥交换算法（`kx=X25519MLKEM768`）。
- **Root 权限迁移**：使用 `pi-famulus mesh transfer-root <peer>` 通过 mTLS 在线两阶段迁移集群 Root 权限。离线迁移流程：源端执行 `pi-famulus mesh export-root <path>` → 安全复制备份 → 目标端执行 `pi-famulus mesh import-root <path>` 并通过 `pi-famulus mesh status --json` 确认 `mesh.is_root` 为 `true` 且 `mesh.mesh_id` 与源端一致 → 原 Root 执行 `pi-famulus mesh demote-root --yes`（也可使用替代单步命令 `pi-famulus mesh export-root <path> --demote`，不可用 `-`）。

## Monitor 与工具

pi-famulus 注册了 `bash`、`subagent`、`monitor`、`agent_message`、`SendMessage`、`ListSessions`、`task_list`、`task_output` 和 `task_stop`。

`monitor` 会对长时间运行命令的输出做去重和合批推送——可用 `wake_on` 仅在匹配行出现时唤醒、`stall_after_ms` 检测静默无输出、以及 `task_stop` 停止监听。完整参数、monitor 生命周期规则与自定义 agent 文件请见[工具参考](https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md)。

## 文档

以下文档目前以英文为主：

| 文档 | 内容 |
| :--- | :--- |
| [cli.md](https://github.com/Leechael/pi-famulus/blob/main/docs/cli.md) | `top`、`serve`、`mesh`、`relay`、`doctor`、`ls`、`show`、`events` |
| [tools.md](https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md) | 工具参数、`monitor` 生命周期、agent 文件、TUI 命令 |
| [design.md](https://github.com/Leechael/pi-famulus/blob/main/docs/design.md) | 守护进程架构、lifeline、唤醒机制、子代理运行器 |
| [relay-policy.md](https://github.com/Leechael/pi-famulus/blob/main/docs/relay-policy.md) | Relay 转发、E2EE、证书固定（pinning）与安全策略 |
| [README.md](https://github.com/Leechael/pi-famulus/blob/main/README.md) | English README |

## License

基于 [MIT License](https://github.com/Leechael/pi-famulus/blob/main/LICENSE) 开源发布。
