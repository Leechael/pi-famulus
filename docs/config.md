# Configuration reference

pi-famulus uses one configuration file:

```text
~/.pi/agent/pi-famulus/config.json
```

Set `PI_FAMULUS_HOME` to move the Famulus home directory, or pass `--home` to the CLI. Changes made by the extension require an extension reload. Daemon-owned settings require a daemon restart; `pi-famulus config set max-load` applies immediately.

## Famulus settings

| Key | Default | Used by | Description |
|---|---|---|---|
| `foregroundBudgetMs` | `20000` | Extension | How long `bash` waits before moving a command to the background, in milliseconds. |
| `subagentBudgetMs` | `45000` | Extension | Default time a `subagent` call waits before running in the background. `subagent.budgetMs` overrides it. |
| `managerPath` | `null` | Extension; `doctor` | Explicit manager executable. |
| `idleTurnGuard` | `true` | Extension | Ends a run once two assistant turns in a row, or three in one run, make only no-op or status calls (`true`, `:`, `pwd`, `exit`, `date`, `echo`, `printf`, `sleep`, `task_list`). The calls are not run; the model sees why. A reply, a wake, or a new message starts the count over. Set `false` to disable. |
| `waitGuard` | `true` | Extension | Before a bash call runs, refuses (without ending the run) a command that waits in bash (`sleep N` with N of 10 or more, or a `sleep` inside a `while`/`until`/`for` body) or detaches a process (a lone `&`, `nohup`, `setsid`, `disown`). Quoted strings, heredoc bodies and comments are ignored. The refusal names the alternative: a persistent monitor, ending the turn, or running in the foreground. Set `false` to disable. |
| `pollGuard` | `true` | Extension | Refuses (without ending the run) a `task_output` on a still-running task when no wake for it arrived since the last read (a `cursor` past 0 pages on and is allowed), and a `task_list` while work runs when no wake, user or peer message arrived since the last list or since work was last started. The refusal says to end the turn, or to start a monitor first when nothing would wake the agent. Set `false` to disable. |
| `peerApproval` | `false` | Extension | When `false` (default), cross-session peer tasks execute end to end without pausing for local user confirmation. Set `true` (also toggleable in `/famulus` settings, applies on the next turn) to require local confirmation for irreversible or external consequential steps requested by peers. |
| `logLevel` | `"info"` | Extension | Accepted values: `debug`, `info`, `warn`, `error`. Currently parsed but not otherwise used. |
| `maxWarmAgents` | `4` | Daemon | Maximum number of warm hosted agents. |
| `goneSessionRetention` | `"24h"` | Daemon | Retention for files belonging to disconnected sessions. |
| `finishedTaskRetention` | `"24h"` | Daemon | Retention for finished task records and output. |
| `maxLoad` | `auto` (CPU count) | Daemon | Host load cap for shell queueing. `0`/unset/`auto` = logical CPUs; `"off"`/`null` disables queueing. |

Retention values are durations such as `"30m"`, `"24h"`, `"7d"`, or `"0s"`.

## Subagent settings

These keys belong in the `subagent` object unless noted otherwise.

| Key | Default | Used by | Description |
|---|---|---|---|
| `budgetMs` | `45000` | Extension | Per-call backgrounding budget in milliseconds. |
| `timeoutMs` | `1800000` | Extension | Soft per-turn budget; reaching it does not stop the child. |
| `overrunRepeatMs` | `600000` | Extension | Interval between repeated overrun notifications. |
| `hardTimeoutMs` | `0` | Extension | Optional per-turn abort limit; `0` disables it. |
| `stallMs` | `300000` | Extension | Inactivity watchdog interval, paused while tools run or a decision is pending. |
| `stallRetries` | `1` | Extension | Automatic retry count after a stall. |
| `stallRetryDelayMs` | `5000` | Extension | Delay before retrying a stalled child. |
| `decisionTimeoutMs` | `600000` | Extension | Maximum wait for a parent response to a decision request. |
| `piCommand` | `null` | Extension | Pi executable, shell command, or JSON argv array for hosted children. `PI_FAMULUS_PI` can also set it. |
| `idleMinMs` | `120000` | Daemon | Minimum warm idle lifetime before parking. |
| `idleGraceMs` | `15000` | Daemon | Grace period after the estimated prompt-cache expiry. |
| `idleMaxMs` | `3600000` | Daemon | Maximum warm idle lifetime. |

## Messaging bridge settings

These keys belong in the `messaging` object in the same `config.json`. When `messaging.enabled` is set, it decides: `true` turns messaging on and `false` turns it off. When it is not set, messaging is on if at least one of these holds, and off otherwise:

- a mesh identity exists: `mesh-membership.bin` or `mesh-root.pk8` in `stateDir/mesh/`, which `pi-famulus mesh init` and `pi-famulus mesh join` write;
- `localOnly` is `true`;
- a `relay` section is present;
- `mcpListen` is not empty;
- `endpoints` is not empty.

The daemon runs no messaging bridge on Windows, so there the unset case is always off.

While messaging is off, the plugin registers no messaging tools (`SendMessage`, `ListSessions`, documented in [tools.md](tools.md)), commands, prompts or completion, and the daemon starts no bridge. `PI_FAMULUS_NO_INTERCOM` also disables messaging. Other messaging settings have no environment-variable or alternate-file overrides. Reload the extension after a change that turns messaging on or off, such as `mesh init`, `mesh join` or editing `enabled`; daemon-owned settings are reloaded when supervision starts and otherwise require a daemon restart.

```json
{
  "messaging": {
    "enabled": false,
    "name": "",
    "sock": "/run/user/1000/pi-famulus/client.sock",
    "stateDir": "~/.pi/agent/pi-famulus/messaging",
    "mcpListen": "",
    "mcpToken": "",
    "mcpAllowNonLoopback": false,
    "remoteMessages": "allow",
    "localOnly": false,
    "eventLogSize": 4096,
    "endpoints": [],
    "mesh": {
      "listen": "",
      "peers": []
    }
  }
}
```

| Key | Default | Description |
|---|---|---|
| `enabled` | `auto` | Not set means the rule above decides; `true`/`false` override it. |
| `name` | `""` | Device name shown by `/famulus` and `pi-famulus top`; the hostname when empty. |
| `server` / `token` / `tlsInsecure` | leftover | Accepted on parse, never dialed. `pi-famulus status --tools --json` lists names that were set in the top-level `legacyRelayIgnored` array. |
| `sock` | See below | Local bridge socket path. |
| `stateDir` | `~/.pi/agent/pi-famulus/messaging` | Device identity and bridge state directory. |
| `mcpListen` | `""` | MCP listener address; empty disables it. |
| `mcpToken` | `""` | MCP bearer token. When empty, the daemon generates and privately stores a stable token. |
| `mcpAllowNonLoopback` | `false` | Explicitly permit a non-loopback MCP listener. |
| `remoteMessages` | `"allow"` | Remote message policy: `allow` or `refuse`. |
| `localOnly` | `false` | Use only local sessions; no mesh listen or dial. |
| `eventLogSize` | `4096` | Maximum retained bridge event-log entries. |
| `endpoints` | `[]` | Webhook endpoint objects. |
| `mesh` | auto when keys exist | Mesh networking. Auto-starts once local identity exists under `stateDir/mesh/`. Use `pi-famulus reload` (or `pi-famulus config set ...`) to hot-reload without restarting the daemon. |
| `mesh.listen` | `0.0.0.0:7447` | `host:port` to accept mesh connections. Use brackets around IPv6 addresses, e.g. `[::1]:7447`. Empty means dial only; port conflicts return an explicit error. |
| `mesh.lanDiscovery` | `true` | Broadcast and listen for LAN peers on UDP `239.255.74.47:7447`. |
| `mesh.peers` | `[]` | `{ "address": "host:port", "key": "<fingerprint or SPKI hex>" }`. Duplicate addresses and port `0` are refused. |

Each webhook endpoint has:

| Key | Default | Description |
|---|---|---|
| `name` | Required | Endpoint name. |
| `url` | Required | HTTPS or loopback webhook URL. |
| `secret` | `""` | Optional webhook secret. |
| `auth` | `"hmac"` | Authentication method. |

The default socket is `$XDG_RUNTIME_DIR/pi-famulus/client.sock` when `XDG_RUNTIME_DIR` is set; otherwise it is `pi-famulus-<uid>/client.sock` under the system temporary directory.

A non-loopback `mcpListen` requires `mcpAllowNonLoopback: true` and a non-empty `mcpToken`. A webhook with a secret must use HTTPS or a loopback URL.

Hosted enrollment is gone. Leftover `server` / `token` / `tlsInsecure` parse and are ignored. Mesh identity lives under `stateDir/mesh/`. Keep `device.json` `device_id`. Set `localOnly: true` for same-machine messaging only.

For the complete create → invite → join → `mesh.listen` / `mesh.peers.address` / `mesh.peers.key` → status setup, see the [two-machine walkthrough](cli.md#two-machine-walkthrough).

`/famulus` distinguishes disabled messaging from connection failures. **Reconnect messaging now** wakes mesh dialers. Currently, peers must be directly reachable on the same LAN; there is no cross-network path, discovery, NAT traversal, or hosted endpoint yet.

## Environment variables

| Variable | Description |
|---|---|
| `PI_FAMULUS_HOME` | Move the Famulus home and its configuration file. |
| `PI_FAMULUS_MANAGER_PATH` | Override the manager executable; `managerPath` has higher priority. |
| `PI_FAMULUS_SHELL` | Select the shell for bash tasks on Windows. |
| `PI_FAMULUS_PI` | Set the Pi command for hosted subagents. |
| `PI_FAMULUS_PAGER` | Select the pager for CLI listings. |
| `PI_FAMULUS_NO_NATIVE_FETCH` | Set to `1` to skip restoring a missing native manager package. |
| `PI_OFFLINE` | Set to `1` to disable native package downloads. |
| `PI_FAMULUS_NO_INTERCOM` | Disable the messaging bridge when present. |
| `HERDR_SOCKET_PATH` | Override the Herdr socket path. |
| `HERDR_SESSION` | Select the Herdr session socket namespace. |
| `HERDR_PANE_ID` | Include Herdr pane metadata when registering a session. |
| `CODEX_HOME` | Codex state root, default `~/.codex`. |
| `CODEX_APP_SERVER_SOCK` | Override the Codex app-server socket; takes precedence over `CODEX_APP_SERVER_SOCKET`. |
| `CODEX_APP_SERVER_SOCKET` | Fallback override for the Codex app-server socket. |
| `CODEX_DESKTOP_IPC_SOCK` | Override the Codex Desktop socket; takes precedence over `CODEX_IPC_SOCK`. |
| `CODEX_IPC_SOCK` | Fallback override for the Codex Desktop socket. |
| `CODEX_THREAD_ID` | Current Codex thread used as the CLI reply or idle-watch target. |

Device credentials are stored separately from ordinary configuration and must not be copied into shared configuration files.
