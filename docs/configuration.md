# Configuration

pi-famulus reads `~/.pi/agent/pi-famulus/config.json`. The directory can be moved with `PI_FAMULUS_HOME` (or `--home` on the CLI). Machine-wide agent limits live in the same file; see [global-capacity.md](global-capacity.md).

```json
{
  "foregroundBudgetMs": 20000,
  "managerPath": null,
  "subagent": { "budgetMs": 45000, "timeoutMs": 1800000, "overrunRepeatMs": 600000,
                "hardTimeoutMs": 0, "stallMs": 300000,
                "stallRetries": 1, "stallRetryDelayMs": 5000,
                "decisionTimeoutMs": 600000,

                "piCommand": null, "idleMinMs": 120000, "idleGraceMs": 15000, "idleMaxMs": 3600000 },
  "maxWarmAgents": 4
}
```

| Key | Default | Meaning |
|---|---|---|
| `foregroundBudgetMs` | 20000 (20s) | How long `bash` waits in the foreground before moving the command to the background. |
| `session.detachOnShutdown` | `false` | Close the manager socket on shutdown without aborting hosted children or stopping shells and monitors. Also `PI_FAMULUS_DETACH_ON_SHUTDOWN=1`. The daemon also reads this key: if it is true and `hosted.parentDisconnectGraceMs` is unset, abort is delayed 15s so a same-session reconnect can reattach. In this mode the supervisor must end a session's work (shells, monitors, hosted children); `pi-famulus kill-session` stops tasks only. Pending wakes are discarded on detach so reconnect can notify and start a turn. Chain steps not yet started and queued children do not survive the parent process. |
| `managerPath` | null | Daemon executable to use; first in the [lookup order](#manager-binary-discovery). |
| `budgetMs` | 45000 (45s) | How long a `subagent` call waits before returning a `run_id` and continuing in the background. |
| `concurrency` | 4 | Default number of a call's subagents that run at once (the call's `concurrency` overrides it, 1–8). |

The `subagent` timeouts are staggered so they do not fire together:

| Key | Default | Meaning |
|---|---|---|
| `stallMs` | 300000 (5 min) | No session events. Paused during `tool_execution_start`…`end` and while a `need_decision` is pending. Streaming providers emit `message_update` on `thinking_delta` / `text_delta` (pi agent-loop), which resets this. Not every provider streams partial thinking, so 2 min can kill a slow reasoning turn; 5 min is the default. |
| `stallRetries` | 1 | Auto-resumes after a stall: the aborted generation is retried on the same session with a continuation prompt (transcript preserved). `0` restores the pre-fix behavior (settle `failed (stalled)` at once). |
| `stallRetryDelayMs` | 5000 | Pause between the stall abort and the retry prompt. Gives a flaked provider stream time to recover before the retry. |
| `decisionTimeoutMs` | 600000 (10 min) | Parent did not reply to `need_decision`. |
| `timeoutMs` | 1800000 (30 min) | Soft budget per child turn (launch or `resume`). Reaching it does not stop the child: the parent gets a `subagent-overrun` wake with the child's last activity and, if it is waiting on a foreground shell, that shell, and decides (`extend`, steer, `interrupt`). Stall retries do not restart it. |
| `overrunRepeatMs` | 600000 (10 min) | Repeat of the `subagent-overrun` wake while the child stays past its budget. `extend` re-arms the deadline at now + `timeout_ms` (default: the child's spawn budget); steering once the deadline has passed postpones the next reminder; reminders are held while the child waits on a `need_decision` reply. |
| `hardTimeoutMs` | 0 (off) | Opt-in ceiling per child turn that aborts the child (and its running shell) and settles it `interrupted (timeout)`. `extend` does not move it. |
| `piCommand` | null | How to start `pi` for a hosted subagent: a path, a shell-quoted command, or a JSON argv array. Also `PI_FAMULUS_PI`. When unset, the extension uses the running pi. |
| `idleMinMs` | 120000 | Shortest time a warm idle subagent stays up. The daemon reads this. |
| `idleGraceMs` | 15000 | Extra time after the estimated prompt-cache expiry before the process is parked. |
| `idleMaxMs` | 3600000 | Longest a warm idle subagent stays up, even if cache warming keeps moving the expiry. |
| `maxWarmAgents` | 4 | Machine-wide cap on warm (process alive) subagents. Past it, the least recently used idle one is parked. Top-level key, read by the daemon. |


All keys above except `foregroundBudgetMs`, `managerPath`, and `maxWarmAgents` belong in the `subagent` object. `maxWarmAgents` is top-level; the daemon reads it from there.

## Daemon keys

The daemon reads these keys from the same file:

| Key | Default | Meaning |
|---|---|---|
| `goneSessionRetention` | `"24h"` | How long a disconnected session's files stay on disk. See [CLI: retention](cli.md#retention-of-gone-sessions). |
| `emptySessionRetention` | `"5m"` | The same for a disconnected session with no task and no agent record. |
| `finishedTaskRetention` | `"24h"` | How long a finished task's record and output stay on disk, even in a connected session. |
| `parkedAgentRetention` | `"24h"` | How long a parked subagent's control record is kept. See [CLI: subagent records](cli.md#retention-of-subagent-records). |
| `subagentSessionRetention` | `"60d"` | How long a subagent's conversation file is kept in `agents/sessions/` after its last write. At least `1d`; a number with no unit is seconds and `m` is minutes (`"60"` is 60 seconds, `"2m"` two minutes). See [CLI: conversation files](cli.md#childrens-conversation-files). |
| `finishedAgentRetention` | `"24h"` | How long finished subagent records and transcripts are kept. Read by the extension at each trim, so no restart is needed. |
| `hosted.parentDisconnectGraceMs` | `0` | How long a crashed parent may stay gone before running hosted children are aborted (ms). `0` aborts immediately. A same-session Hello cancels the abort. |
| `logMaxBytes` | `16777216` (16 MiB) | Rotate `manager.log`, the daemon `events.jsonl` and each session's `events.jsonl` when a file reaches this many bytes. `0` disables rotation. A session log is checked when the daemon writes to it and keeps one old file. |
| `logMaxFiles` | `4` | How many daemon log files to keep, including the current one (`manager.log`, `manager.log.1`, …). |
| `maxLoad` | auto (CPU count) | Host/managed load cap for shell queueing. Change with `pi-famulus config set max-load`; see [global capacity](global-capacity.md). |
| `loadPolicy` | `"hybrid"` | Shell load scheduling policy (`"hybrid"`, `"managed"`, `"host"`). Change with `pi-famulus config set load-policy`; see [global capacity](global-capacity.md). |

The retention keys take a duration such as `"30m"` or `"0s"`: a number with a unit of `ms`, `s`, `m` (minutes), `h` or `d`; the daemon reads a number with no unit as seconds. `subagentSessionRetention` below `1d` is invalid. The daemon reads its keys when it starts, so restart it after changing them. An invalid value falls back to that setting's default, and `pi-famulus doctor` reports it for the keys the daemon reads.

**Monitors after a parent restart:** a new pi process does not re-watch previous-process monitors and does not restore `wake_on`, `timeout_ms` / `persistent`, or `stall_after_ms`. It sends one custom message (`details.kind: "session-recovery"`, plain-text body, not an XML `<pi-famulus-wake>` envelope) listing each of this session's monitors (still running, or ended while the parent was gone) with status, unread output if any, and the log path. Structured copies of those facts are also on `details.monitorFacts`. The model decides whether to `task_output`, `task_stop`, or start a new monitor. A second restart does not repeat ids already in that wake. Unwatched running monitors are not timed out by this process; when one later exits, a `monitor-terminal` wake is sent immediately and starts a turn (it is not coalesced into the 10s watched-monitor batch, and it is not the passive clean-exit path). Same-process `/reload` keeps watching as before.

## Messaging bridge keys

The messaging bridge reads only the `messaging` object in this same file. Messaging is always on under Linux and macOS (a one-shot `pi -p` or JSON-mode session, which does not use the daemon, takes no part in it): no key turns it on or off, and an `enabled` key left in the file is ignored, whether it is `true` or `false`. Earlier versions read `"enabled": false` as off, so a machine upgraded with that key runs messaging afterwards, and joins the mesh or connects to the relay if it has a mesh identity or a `relay` section; set `localOnly: true` before upgrading to keep it off the network (see [messaging bridge settings](config.md#messaging-bridge-settings)). `PI_FAMULUS_NO_INTERCOM` is for test harnesses: while it is set, the daemon starts no bridge.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | leftover | Parsed and ignored, whether `true` or `false`: not a switch, messaging is always on. `pi-famulus doctor` warns when it is set, and `pi-famulus status --tools --json` reports `"legacyEnabledIgnored": true`. |
| `name` | `""` | Name of this machine while it takes part in no mesh (it has no mesh identity, or `localOnly` is set), shown by messaging status surfaces; the hostname when empty. `mesh init` and `mesh join` take it as the device name when `--name` is not passed (when it is empty, the hostname without one trailing `.local`), and a machine that takes part in a mesh is shown under that [device name](cli.md#device-names), which is held to the rules given there. |
| `server` / `token` / `tlsInsecure` | leftover | Parsed; the hosted relay they configured is gone, so they are ignored and never dialed. `pi-famulus status --tools --json` reports the names that are set in `"legacyRelayIgnored"`. |
| `sock` | `$XDG_RUNTIME_DIR/pi-famulus/client.sock`, or `pi-famulus-<uid>/client.sock` under the temporary directory | Local bridge socket, for the `pi-famulus` messaging commands. Sessions do not register on it. |
| `stateDir` | `"~/.pi/agent/pi-famulus/messaging"` | Device identity and bridge state directory. |
| `mcpListen` | `""` | MCP listener address; empty disables it. |
| `mcpToken` | `""` | MCP bearer token; empty generates a stable private token. |
| `mcpAllowNonLoopback` | `false` | Permit a non-loopback MCP listener. Also requires a non-empty `mcpToken`. |
| `remoteMessages` | `"allow"` | Remote message policy: `allow` or `refuse`. |
| `localOnly` | `false` | Local sessions only; no mesh or relay. |
| `eventLogSize` | leftover | Parsed and ignored: the bridge keeps no event log. `pi-famulus doctor` warns when it is set, and `pi-famulus status --tools --json` reports `"legacyEventLogSizeIgnored": true`. |
| `endpoints` | `[]` | Webhook objects with required `name` and `url`, optional `secret` (default empty), `auth` (default `"hmac"`), and `relayPlaintext` (default `false`). Secret-bearing webhooks require HTTPS or a loopback URL. |
| `mesh.listen` | `0.0.0.0:7447` | Reachable `host:port` on which this machine accepts mesh connections; use brackets around IPv6 addresses. Empty means dial only. |
| `mesh.lanDiscovery` | `true` | Broadcast and listen for LAN peers on UDP `239.255.74.47:7447`. |
| `mesh.peers` | `[]` | Peers with `address` (nonzero port required) and optional `key`. Pin `key` to the remote machine's device fingerprint or SPKI hex, in small or capital letters; both name the same device. An address with a key is not dialled while its device is linked through another address, and wherever `mesh status --json` lists the address it gives the device's fingerprint, however the key is written. An entry whose key is this machine's own is left out, and the daemon's log says so: its address is then dialled only for a device that the peer book records there, pinned to that device, and not for an address that was only heard in a LAN beacon. |
| `relay` | unset | External device relay: `{ "url": "wss://host[:port]/relay/v1", "key": "<64 hex digits>" }`. The key is the relay's SHA-256 TLS SPKI fingerprint, not a token or the mesh root. Optional `transport`: `rpk` (default), `https` or `ohttp`. With `ohttp` the `url` is `https://host[:port]/relay/v2`, `ohttpRelay` (an `https` URL) is required, and `ohttpGateway` (an `https` URL) and `ohttpStreaming` (`auto` by default, `chunked` or `poll`) are optional; the three `ohttp…` keys are refused with any other transport. |

See the [two-step LAN walkthrough](cli.md#two-step-lan-walkthrough) for mesh enrollment and direct connections. The optional external relay supports both existing root-signed mesh Members and restricted `First -> Member` onboarding / renewal while the mesh root is connected to the relay. Use `session-id@device-fingerprint` for a relay-only destination; relay listings alone do not authorize a bare name. Device message bodies travel in end-to-end encrypted envelopes, without a plaintext fallback. The relay can see routing metadata and receipt proofs. The manager connects to an external relay.

A webhook is a separate plaintext exception. A manager advertises it to the relay only if that endpoint sets `relayPlaintext = true`, and the relay server must also allow plaintext endpoints (`plaintext_endpoints`). Use the exact `webhook/<name>@<owner-device-fingerprint>` to send through the relay. The relay can read the body and hold it in an inbox until the owner claims it or the item expires; the webhook URL and secret stay with the owner. `queued` with `authority: "relay"` means the relay accepted the item into its inbox, not that the webhook received a POST. A timeout or uncertain HTTP outcome remains unsigned `unknown`; it is not proof that nothing was sent. `last_hop: "unencrypted"` identifies the hop outside end-to-end protection, even when the POST uses HTTPS. The opt-in does not change local or direct mesh webhook behavior.

`pi-famulus mesh status --json` and `pi-famulus status --tools --json` report the relay connection state, failure reason, and retry time separately from mesh. A malformed relay setting, a missing Member, or a pin mismatch does not disable the local bridge. If the persisted ingress clock advanced by more than five minutes in one step, status reports the largest observed delta as `ingress_floor_forward_jump_ms`.

Message order is kept only in two narrow places. The sends that one mesh connection reads are queued for their target in the order that connection read them; nothing orders them against sends read from another connection of the same device, such as the one that replaces it after a reconnect. The relay scans the messages it may deliver to a device at that moment in the order it admitted them; a message for a paused session, or one that policy holds back, is passed over, and later ones go out first. Nothing orders a message that went through the relay against one that went over a direct mesh link: each message picks its route when it is sent, so one that waited at the relay while its target was unreachable can arrive after a later one that was sent directly. A message that the relay delivers again after a dropped connection can also arrive after newer ones; the recipient drops the copy if it already has the message. A sender that needs two messages taken in a fixed order should wait until the first is reported `delivered` or `read` before it sends the second.

On a machine that is in a mesh, `pi-famulus status --tools --json` counts under `mesh.receiptsDropped` the receipts that this machine read from a mesh connection and did not pass on to the session that sent the message, since the daemon started. `overflow`: the connection had more than 320 receipts waiting. `connectionEnded`: the connection ended with the receipt still waiting. `nativeTimeout`: the Claude session that sent the message did not take the receipt within a second; a final status is passed on again later. `localWriteFailed`: the write to the Pi session that sent the message failed or was not confirmed within a second, which includes a session that has exited. The device that wrote such a receipt does not write it again once its connection has confirmed reading it, so a count above zero means that a sender may never be shown that status of its message.

## Environment variables

| Variable | Meaning |
|---|---|
| `PI_FAMULUS_HOME` | Moves the home directory (default `~/.pi/agent/pi-famulus`). |
| `PI_FAMULUS_MANAGER_PATH` | Daemon executable to use; second in the lookup order. |
| `PI_FAMULUS_PAGER` | Pager for CLI listings; see [CLI: global options](cli.md#global-options). |
| `PI_FAMULUS_SHELL` | Windows only: the shell the daemon uses for `bash` commands. |
| `PI_FAMULUS_NO_NATIVE_FETCH` | Set to `1` to skip installing a missing platform package into the user cache. The session stays degraded until a binary is found by the lookup below. |
| `PI_FAMULUS_DETACH_ON_SHUTDOWN` | Set to `1` to close the manager socket on shutdown without aborting hosted children or stopping shells and monitors. The daemon does not read this env: also set `session.detachOnShutdown` (implies a 15s abort grace) or `hosted.parentDisconnectGraceMs`. |

## Manager binary discovery

The npm package installs the matching native manager through an exact-version optional dependency. When the extension starts the daemon it looks for the executable in this order:

1. Executable `managerPath` from `config.json`.
2. Executable `PI_FAMULUS_MANAGER_PATH`.
3. The exact-version native npm package. When no usable exact-version package is found, the same version in the user cache (`$XDG_CACHE_HOME/pi-famulus/native/<version>/<platform>-<arch>` on Linux and macOS, or `~/.cache/pi-famulus/native/<version>/<platform>-<arch>` when `XDG_CACHE_HOME` is unset; `%LOCALAPPDATA%\pi-famulus\native\...` on Windows).
4. Executable `~/.pi/agent/pi-famulus/bin/pi-famulus` (or the equivalent under `PI_FAMULUS_HOME`).
5. Executable `pi-famulus` on `PATH`.

On Windows the file name in steps 4 and 5, and inside the native package, is `pi-famulus.exe`. An arbitrary different-version native npm package is never substituted. Installing or updating the npm package does not move runtime state or copy a binary into the shared home. The `pi-famulus` CLI that npm installs (`npx pi-famulus --help`) runs this same native package.

## Degraded startup

If the manager is missing or cannot start, the extension warns in the TUI. Bash then runs locally, so auto-backgrounding and manager-backed output and history are unavailable. `task_*` and `monitor` report that they are disabled. Subagent calls fail with that startup diagnosis; there is no in-process fallback. (A one-shot session never uses the daemon: its bash and [subagents](tools.md#one-shot-mode-pi--p-and-json-mode) run without it.) Fix the installation, or point to a binary with `PI_FAMULUS_MANAGER_PATH` or `managerPath`. If optional dependencies were omitted at install time, reinstall with them enabled. `pi update --extensions` runs npm install; an `omit=optional` npm setting removes the platform package during that update. The next session installs that exact package into the cache in step 3, in the background, including when the installed copy is the wrong version or not executable. Set `PI_FAMULUS_NO_NATIVE_FETCH=1` or run pi with `PI_OFFLINE=1` to keep the missing package as a degraded start.

If the extension is loaded outside pi and pi's bundled `pi-tui` cannot be resolved, a one-time console warning says the interactive `/tasks` views use a reduced text fallback. Load the extension through pi for the full UI.
