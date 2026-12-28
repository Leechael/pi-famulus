<div align="center">
  <img src="https://raw.githubusercontent.com/Leechael/pi-famulus/main/assets/logo.png" alt="pi-famulus" width="120" />
  <h1>pi-famulus</h1>
  <p><b>Keep your main agent focused. Hand off the rest.</b></p>
  <p>English · <a href="https://github.com/Leechael/pi-famulus/blob/main/README_CN.md">中文</a></p>
  <p>Subagents, auto-backgrounding bash, and PQC-secured cross-session mesh for <a href="https://pi.dev">pi</a>. One Rust daemon runs the shells, monitors, and peer links so results wake your agent without polling.</p>
  <p>
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md">Tools</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/cli.md">CLI</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/design.md">Architecture</a> ·
    <a href="https://github.com/Leechael/pi-famulus/blob/main/docs/relay-policy.md">Relay Policy</a>
  </p>
  <a href="https://www.npmjs.com/package/pi-famulus"><img src="https://img.shields.io/npm/v/pi-famulus?style=flat-square" alt="npm"></a>
  <a href="https://github.com/Leechael/pi-famulus/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Leechael/pi-famulus/ci.yml?branch=main&style=flat-square&label=ci" alt="CI"></a>
  <a href="https://github.com/Leechael/pi-famulus/stargazers"><img src="https://img.shields.io/github/stars/Leechael/pi-famulus?style=flat-square" alt="Stars"></a>
  <a href="https://github.com/Leechael/pi-famulus/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg?style=flat-square" alt="License"></a>
  <a href="https://github.com/Leechael/pi-famulus/commits"><img src="https://img.shields.io/github/commit-activity/m/Leechael/pi-famulus?style=flat-square" alt="Commits"></a>
  <a href="https://x.com/leechael"><img src="https://img.shields.io/badge/follow-leechael-red?style=flat-square&logo=x" alt="X"></a>
</div>

## Install & Quickstart

```bash
pi install npm:pi-famulus
```

Requires pi 1.0.0+. Native Rust daemon binaries ship for Linux, macOS (13+), and Windows (`x64` / `arm64`) as optional dependencies—keep optional dependencies enabled. Do not install alongside `pi-subagents` or `pi-background-tasks` ([package conflicts](https://github.com/Leechael/pi-famulus/blob/main/docs/development.md#conflicts-with-other-packages)).

```bash
pi-famulus top     # Live TUI dashboard (sessions, tasks, subagents, mesh & relay latency)
pi-famulus serve   # Run or inspect the machine-wide Rust daemon
```

- **Auto-backgrounding `bash`**: Commands running past 20s move to the background and wake the agent on exit.
- **Subagents**: Parallel or chained `pi --mode rpc` workers with foreground-only `bash`, stall recovery, and overrun wakes.
- **TUI commands**: `/tasks` (live list, `ctrl+x` to stop), `/reply <child> <text>`, `/attach <id>`, `/famulus`, `/rename`.

In print and JSON modes (`pi -p`) the extension does not use the daemon: `bash` runs in the foreground, there are no background tasks or monitors, and a `subagent` call returns when its subagents have finished.

## Mesh & Relay

pi-famulus connects pi sessions across machines over an mTLS peer-to-peer mesh with optional relay forwarding.

- **Zero-config LAN & Relay**: Auto-discovers and meshes LAN peers out of the box. Manage clusters and relays with:
  - `pi-famulus mesh init` / `pi-famulus mesh invite` / `pi-famulus mesh join <token>` / `pi-famulus mesh status`
  - `pi-famulus relay serve` and `pi-famulus mesh relay set <url> --pin <hex>`
- **Post-Quantum Security (PQC)**:
  - **Transport**: Pure-Rust hybrid `X25519MLKEM768` for TLS 1.3 Mesh & Relay links, with automatic `X25519` fallback.
  - **Relay E2EE**: `X-Wing` (`SUITE_ID = 0x0002`) for Relay E2EE prekeys and encrypted envelopes.
- **Live Observability (`pi-famulus top`)**: The **Network** tab shows per-peer and relay WebSocket Ping/Pong RTT latency (`<1ms`, color-coded `ms`) and the negotiated TLS key exchange (`kx=X25519MLKEM768`).
- **Root Transfer**: Transfer cluster root authority live over mTLS with `pi-famulus mesh transfer-root <peer>`. Offline flow: `pi-famulus mesh export-root <path>` → copy backup securely → `pi-famulus mesh import-root <path>` on target (confirm via `pi-famulus mesh status --json` that `mesh.is_root` is `true` and `mesh.mesh_id` matches) → `pi-famulus mesh demote-root --yes` on old root (or pass `--demote` to `export-root <path>`, which cannot use `-`).

## Monitor & Tools

pi-famulus registers `bash`, `subagent`, `monitor`, `agent_message`, `SendMessage`, `ListSessions`, `task_list`, `task_output`, and `task_stop`.

`monitor` streams deduplicated, batched output for long-running commands—use `wake_on` to wake only on matching lines, `stall_after_ms` to detect silent producers, and `task_stop` to stop it. See the [Tool Reference](https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md) for full parameters, monitor lifecycle rules, and custom agent files.

## Docs

| Document | Covers |
| :--- | :--- |
| [cli.md](https://github.com/Leechael/pi-famulus/blob/main/docs/cli.md) | `top`, `serve`, `mesh`, `relay`, `doctor`, `ls`, `show`, `events` |
| [tools.md](https://github.com/Leechael/pi-famulus/blob/main/docs/tools.md) | Tool parameters, `monitor` lifecycle, agent files, TUI commands |
| [design.md](https://github.com/Leechael/pi-famulus/blob/main/docs/design.md) | Daemon architecture, lifeline, wakes, subagent runner |
| [relay-policy.md](https://github.com/Leechael/pi-famulus/blob/main/docs/relay-policy.md) | Relay forwarding, E2EE, pinning, and security policy |
| [README_CN.md](https://github.com/Leechael/pi-famulus/blob/main/README_CN.md) | 中文说明 (Chinese README) |

## License

Released under the [MIT License](https://github.com/Leechael/pi-famulus/blob/main/LICENSE).
