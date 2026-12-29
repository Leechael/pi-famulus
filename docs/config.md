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
| `pollGuard` | `true` | Extension | Refuses a `task_output` on a still-running task when no wake for it arrived since the last read (a `cursor` past 0 pages on and is allowed), and a `task_list` while work runs when no wake, user or peer message arrived since the last list or since work was last started. The first blocked turn leaves the run open so the agent can start a monitor or end its turn cleanly; a consecutive repeat poll turn terminates the run. Set `false` to disable. |
| `peerApproval` | `false` | Extension | When `false` (default), cross-session peer tasks execute end to end without pausing for local user confirmation. Set `true` (also toggleable in `/famulus` settings, applies on the next turn) to require local confirmation for irreversible or external consequential steps requested by peers. |
| `logLevel` | `"info"` | Extension | Accepted values: `debug`, `info`, `warn`, `error`. Currently parsed but not otherwise used. |
| `maxWarmAgents` | `4` | Daemon | Maximum number of warm hosted agents. |
| `goneSessionRetention` | `"24h"` | Daemon | Retention for files belonging to disconnected sessions. |
| `emptySessionRetention` | `"5m"` | Daemon | Retention for a disconnected session with no task and no agent record. |
| `finishedTaskRetention` | `"24h"` | Daemon | Retention for finished task records and output. |
| `parkedAgentRetention` | `"24h"` | Daemon | Retention for a parked hosted agent's control record. |
| `subagentSessionRetention` | `"60d"` | Daemon | Retention for a hosted agent's conversation file after its last write. At least `"1d"`. |
| `finishedAgentRetention` | `"24h"` | Extension | Retention for finished subagent records and transcripts. Read at each trim; no restart is needed. |
| `maxLoad` | `auto` (CPU count) | Daemon | Host/managed load cap for shell queueing. `0`/unset/`auto` = logical CPUs; `"off"`/`null` disables queueing. |
| `loadPolicy` | `"hybrid"` | Daemon | Shell load scheduling policy: `"hybrid"` (managed + host with floor), `"managed"` (managed tasks only), or `"host"`. |

Retention values are durations such as `"30m"`, `"24h"`, `"7d"`, or `"0s"`, where `m` is minutes; the daemon reads a number with no unit as seconds, so `"60"` is 60 seconds and `"2m"` is two minutes. `subagentSessionRetention` has a minimum of one day: a smaller value is invalid, and the `/famulus` settings page refuses it. An invalid value falls back to that setting's default. What each rule keeps is described in [cli.md](cli.md#retention-of-gone-sessions).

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

These keys belong in the `messaging` object in the same `config.json`. Messaging is always on under Linux and macOS and has no setting that turns it off: the daemon starts its bridge with or without a `messaging` object and with or without a mesh identity, and the plugin registers the messaging tools (`SendMessage`, `ListSessions`, documented in [tools.md](tools.md)), commands, prompts and completion in every parent session, except a one-shot one (`pi -p`, JSON mode), which does not use the daemon and takes no part in messaging. The keys below decide how far messages travel, not whether messaging runs: `localOnly` keeps them on this machine, and a mesh identity (`pi-famulus mesh init`, `pi-famulus mesh join`) or a `relay` section reaches other machines.

A machine with no mesh identity and no relay is local-only: its sessions message each other and no other machine. That is not an error. While a daemon is running, `pi-famulus doctor` prints `ok    messaging bridge: sessions on this machine can message each other; ...` and points at `pi-famulus mesh init` and `pi-famulus mesh join`, `/famulus` and `pi-famulus top` show `local-only`, and the pi footer shows no messaging text, which it only does for a problem. A relay or `mesh.peers` configured without a mesh identity, and a mesh identity that cannot be read, are still reported as errors.

There is one bridge per user on the default socket. When several homes (`PI_FAMULUS_HOME`) set no `sock`, the daemon that starts first holds it. Another home's daemon then runs no bridge and is not broken: its sessions get no messaging for now, `pi-famulus doctor` warns that another pi-famulus home of this user runs the messaging bridge, `/famulus` and `pi-famulus status` show the same reason, and it starts its own bridge once the first daemon is gone. A `sock` the config names and that something else already listens on is still an error.

On a machine that never configured messaging the bridge does this much. It listens on its own Unix socket (`$XDG_RUNTIME_DIR/pi-famulus/client.sock`, or `pi-famulus-<uid>/client.sock` under the temporary directory) and keeps its state in `<home>/messaging/`. The socket is what the `pi-famulus` messaging commands talk to. No session registers on it: the extension registers a pi session through the manager, and a `register` request sent to the socket is refused. It publishes itself and the pi sessions registered with it into Claude Code's session registry, `~/.claude/sessions` (created if missing), each with a socket in the directory running Claude Code sessions use, or else in `cc-socks` under `/run/user/<uid>` or `/tmp`, so that Claude Code sessions on the machine and pi sessions can message each other; Codex sessions take part while the daemon is supervised by `pi-famulus serve` or the service. Each published pi session has one helper process of its own. It opens no network listener and connects to no other machine until the machine has a mesh identity.

An `enabled` key left in a `config.json` written for an earlier version is accepted and ignored, whether it is `true` or `false`. It is not a switch and it changes no other setting: a machine with `"enabled": false` and a mesh identity or a `relay` section is on the mesh or the relay like any other. That is a change for a machine that is upgraded with the key in its file. Earlier versions read `"enabled": false` as off: the daemon started no bridge, and the machine neither sent nor received messages. After the upgrade messaging runs, and a machine that has a mesh identity or a `relay` section joins the mesh or connects to the relay without anything else being changed. To keep such a machine off the network, write `"localOnly": true` into its `messaging` object before upgrading: its sessions then message each other, and it neither listens on nor dials the mesh or the relay. `pi-famulus doctor` warns that the key is set and ignored, `pi-famulus status --tools --json` reports `"legacyEnabledIgnored": true`, the daemon logs `messaging.enabled ignored` when the bridge starts, and `pi-famulus config get messaging.enabled` and `pi-famulus config set messaging.enabled <value>` fail with a message that the key was removed. Nothing rewrites the file; delete the key to end the report.

`server`, `token` and `tlsInsecure` are left over the same way. They configured the hosted relay that earlier versions enrolled with. That client is gone, so the three keys are accepted and ignored, and nothing dials the server they name. `pi-famulus status --tools --json` lists the ones that are set (a non-empty `server` or `token`, `"tlsInsecure": true`) in `"legacyRelayIgnored"`, and the daemon logs `leftover relay settings ignored` with their names when the bridge starts. `pi-famulus doctor` does not mention them. Nothing rewrites the file; delete the keys to end the report. Other machines are reached through the mesh or the `relay` section.

`eventLogSize` is left over too. It capped an in-memory log of bridge events that no command could read, and that log is gone. The key is still parsed and is otherwise ignored: a non-negative integer loads and is reported, `null` loads as if the key were absent and is not reported, and anything else is still a configuration error. For an integer, `pi-famulus doctor` warns that it is set, `pi-famulus status --tools --json` reports `"legacyEventLogSizeIgnored": true`, and the daemon logs `messaging.eventLogSize ignored` when the bridge starts. Nothing rewrites the file; delete the key to end the report. `/famulus` no longer offers the setting.

The daemon runs no messaging bridge on Windows, and the plugin registers no messaging there.

`PI_FAMULUS_NO_INTERCOM` is for test harnesses that start managers or pi sessions which must stay out of messaging. While it is present in the daemon's environment the daemon starts no bridge: it binds no bridge socket, writes no messaging state and answers messaging requests with `E_INTERCOM_DISABLED`. While it is present in pi's environment the plugin registers no messaging tools, commands, prompts or completion. Other messaging settings have no environment-variable or alternate-file overrides. Daemon-owned settings are reloaded when supervision starts and otherwise require a daemon restart.

```json
{
  "messaging": {
    "name": "",
    "sock": "/run/user/1000/pi-famulus/client.sock",
    "stateDir": "~/.pi/agent/pi-famulus/messaging",
    "mcpListen": "",
    "mcpToken": "",
    "mcpAllowNonLoopback": false,
    "remoteMessages": "allow",
    "localOnly": false,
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
| `enabled` | leftover | Accepted on parse and ignored, whether `true` or `false`: not a switch, messaging is always on. `pi-famulus doctor` warns when it is set and `pi-famulus status --tools --json` reports `"legacyEnabledIgnored": true`. |
| `name` | `""` | Name of this machine while it takes part in no mesh (it has no mesh identity, or `localOnly` is set), shown by `/famulus` and `pi-famulus top`; the hostname when empty. `mesh init` and `mesh join` take it as the device name when `--name` is not passed (when it is empty, the hostname without one trailing `.local`), and a machine that takes part in a mesh is shown under that [device name](cli.md#device-names), which is held to the rules given there. |
| `server` / `token` / `tlsInsecure` | leftover | Accepted on parse; the hosted relay they configured is gone, so they are ignored and never dialed. `pi-famulus status --tools --json` reports the names that are set in `"legacyRelayIgnored"`. |
| `sock` | See below | Local bridge socket path. |
| `stateDir` | `~/.pi/agent/pi-famulus/messaging` | Device identity and bridge state directory. |
| `mcpListen` | `""` | MCP listener address; empty disables it. |
| `mcpToken` | `""` | MCP bearer token. When empty, the daemon generates and privately stores a stable token. |
| `mcpAllowNonLoopback` | `false` | Explicitly permit a non-loopback MCP listener. |
| `remoteMessages` | `"allow"` | Remote message policy: `allow` or `refuse`. |
| `localOnly` | `false` | Use only local sessions: no mesh listener, no dialing, no LAN discovery and no relay connection. |
| `eventLogSize` | leftover | Accepted on parse and ignored: the bridge keeps no event log. `pi-famulus doctor` warns when it is set and `pi-famulus status --tools --json` reports `"legacyEventLogSizeIgnored": true`. |
| `endpoints` | `[]` | Webhook endpoint objects. |
| `mesh` | auto when keys exist | Mesh networking. Auto-starts once local identity exists under `stateDir/mesh/`. Use `pi-famulus reload` (or `pi-famulus config set ...`) to hot-reload without restarting the daemon. |
| `mesh.listen` | `0.0.0.0:7447` | `host:port` to accept mesh connections. Use brackets around IPv6 addresses, e.g. `[::1]:7447`. Empty means dial only; port conflicts return an explicit error. The machine tells its peers, and puts into its invites, the addresses this listener is bound to (`addrs:` in `mesh status`), whichever way `mesh.listen` is written. Bound to `0.0.0.0`, those are the machine's IPv4 addresses that another machine can reach. Bound to `[::]`, they are its IPv6 addresses and, where that listener takes IPv4 connections too, as it does on Linux and macOS by default, its IPv4 addresses as well. Bound to one address, such as `192.168.1.5:7447`, it is that address alone; a link-local one is told without its zone, and another machine cannot dial it as it stands. A machine it links to also records the port of this listener with the address the link came from; the port is told over a link only when the listener takes connections at the address that link leaves this machine from. A host name binds the first address it resolves to on this machine that can be bound. The name is told as written, followed by that address if another machine can be expected to reach it: an invite carries the name, and a machine that is told over a link takes the address. A name that leads to a wildcard, as `0` does, is told as that wildcard is. `mesh invite` works these addresses out without asking the daemon: with port `0`, where the system chooses the port, the invite carries no address, and a name that does not resolve on the machine that makes the invite is carried as written, with a note on stderr. |
| `mesh.lanDiscovery` | `true` | Broadcast and listen for LAN peers on UDP `239.255.74.47:7447`. A machine that hears an announcement dials the address it came from. A listener on `0.0.0.0`, or on a `[::]` that takes IPv4 connections, takes a connection there whichever address that is, and the machine always announces itself. With a listener on one address the machine announces itself only when the system sends the announcement from that address, and not when the system does not tell which address it sends from. With a listener on a `[::]` that takes no IPv4 connections it does not announce itself: announcements go out over IPv4. |
| `mesh.peers` | `[]` | `{ "address": "host:port", "key": "<fingerprint or SPKI hex>" }`. `key` is optional and pins the address to one device. It is the device's fingerprint or its public key as the hex of the DER SPKI, in small or capital letters; both name the same device. An address with a key is not dialled while its device is linked through another address, and wherever `mesh status --json` lists the address it gives the device's fingerprint, however the key is written. An entry whose key is this machine's own is left out, and the daemon's log says so: its address is then dialled only for a device that the peer book records there, pinned to that device, and not for an address that was only heard in a LAN beacon. Duplicate addresses and port `0` are refused. |
| `relay` | unset | Relay for machines of one mesh that cannot connect to each other directly: `{ "url": "wss://host[:port]/relay/v1", "key": "<64 hex digits>" }`. `key` is the relay's SHA-256 TLS SPKI fingerprint, not a token or the mesh root. Optional `transport`: `rpk` (default), `https` or `ohttp`. With `ohttp` the `url` is `https://host[:port]/relay/v2`, `ohttpRelay` (an `https` URL) is required, and `ohttpGateway` (an `https` URL) and `ohttpStreaming` (`auto` by default, `chunked` or `poll`) are optional; the three `ohttp…` keys are refused with any other transport. Written by `pi-famulus mesh relay set` and by `pi-famulus mesh join` when the invite carries a relay. |

Each webhook endpoint has:

| Key | Default | Description |
|---|---|---|
| `name` | Required | Endpoint name: 1 to 128 letters, digits, `-`, `_` or `.`, and not `.` or `..`. |
| `url` | Required | HTTPS or loopback webhook URL. |
| `secret` | `""` | Optional webhook secret. |
| `auth` | `"hmac"` | Authentication method. |

The default socket is `$XDG_RUNTIME_DIR/pi-famulus/client.sock` when `XDG_RUNTIME_DIR` is set; otherwise it is `pi-famulus-<uid>/client.sock` under the system temporary directory.

A non-loopback `mcpListen` requires `mcpAllowNonLoopback: true` and a non-empty `mcpToken`. A webhook with a secret must use HTTPS or a loopback URL.

See [Antigravity CLI as an MCP client](agy-mcp.md) for loopback client setup and the limits of using MCP without a registered intercom session.

Hosted enrollment is gone, and `server` / `token` / `tlsInsecure` are leftover keys (see above). Mesh identity lives under `stateDir/mesh/`. A `device.json` that an earlier version wrote into `stateDir` is no longer read or written: the daemon leaves it where it is, and it can be deleted. Set `localOnly: true` for same-machine messaging only.

For the complete `mesh init` → `mesh invite` → `mesh join` → `mesh status` setup, see the [two-step LAN walkthrough](cli.md#two-step-lan-walkthrough).

The settings pages of `/famulus` list every retention setting (`goneSessionRetention`, `emptySessionRetention`, `finishedTaskRetention`, `parkedAgentRetention`, `finishedAgentRetention`, `subagentSessionRetention`), and its [Storage page](cli.md#storage-page-famulus-in-pi) shows what each store under the home holds and how much disk it uses.

`/famulus` distinguishes disabled messaging from connection failures. **Reconnect messaging now** wakes the mesh dialers and the relay connection instead of waiting for their backoff.

Machines of one mesh connect to each other directly where they can. On the same LAN they find each other (`mesh.lanDiscovery`). Elsewhere one of them dials an address of the other, taken from `mesh.peers`, `pi-famulus mesh peers add` or the invite, and has to reach that machine's `mesh.listen` port: there is no NAT traversal. Machines that cannot connect directly exchange messages through a relay that both can reach, named in the `relay` section (`pi-famulus mesh relay set <url> --pin <hex>`, or carried by the invite). A relay is a separate process, `pi-famulus relay serve`, and none is configured by default: starting the manager never starts one. See [External relay](cli.md#external-relay) and [Standalone relay and hosted policy](relay-policy.md).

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
| `PI_FAMULUS_NO_INTERCOM` | For test harnesses: when present, the daemon starts no messaging bridge and the plugin registers no messaging. |
| `PI_FAMULUS_TEST_MESH_LISTEN` | For test harnesses: the mesh listen address when `mesh.listen` is not set, in place of `0.0.0.0:7447`. An empty value is ignored; to run without a listener, set `mesh.listen` to an empty string. |
| `PI_FAMULUS_NO_LAN_DISCOVERY` | When present, the daemon sends and listens for no LAN discovery beacons, whatever `mesh.lanDiscovery` says. |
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
