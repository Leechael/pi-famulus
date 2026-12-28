# pi-famulus CLI

Standalone operations manual for the `pi-famulus` binary.

The pi extension talks to the daemon over a socket. These subcommands are the human and scripting surface for inspection, debugging, and smoke tests. Human-readable tables are **not** a wire contract; use `--json` (on `status`, `sessions`, `ls`, `show`, `top`, `stats`, `events`) for scripts.

From the CLI alone you can answer: what is each session doing and where (cwd), what is running or just finished, why did it end, what did this subagent do, why didn't a notification arrive, and is the system healthy.

## Which command answers which question

| Question | Command |
|---|---|
| Is the daemon healthy? | `pi-famulus doctor` (non-zero exit on any failure), `pi-famulus status` |
| What is each pi session doing, and where? | `pi-famulus sessions` (connected sessions: PID, CWD, running/tasks/agents) |
| What is running / just finished? | `pi-famulus ls [-a] [--session P] [--cwd DIR] [--since 10m] [--json]` (what is running, newest first; `-a` adds connected sessions' finished work; KIND, CWD, STATUS, DUR, EXIT, REASON). A session that exits drops its finished rows from `ls` at once, and drops out of `sessions` too once nothing of it is still running; either way its running work stays listed until it ends, and its agent records, transcripts and events stay reachable for at least `goneSessionRetention` (default 24h); a finished task's own record can expire sooner under `finishedTaskRetention` |
| Why did this end? What did it print? | `pi-famulus show <id>` (shell, monitor, `ch_…` agent or `run_…`) |
| What did this subagent do? | `pi-famulus agent <ch_id> [-f] [--full]` (live transcript) |
| Talk to a hosted subagent | `pi-famulus attach <child-id>` opens `top` on that agent: the transcript is live, Enter sends, Alt-Enter queues a follow-up, Esc twice aborts |
| Which subagent spent how much CPU on which kind of task? | `pi-famulus stats [--by agent\|kind\|agent,kind] [--since 2h]` (tasks, wall, CPU, average cores, unmeasured, killed); `ls` shows CPU and CORES per finished task |
| Why didn't a notification arrive? | `pi-famulus events [-f] [--id X]` (task lifecycle + wake emit/deliver/inject/dedupe/drop; `wake.inject lag_ms` = how long a wake waited before the model saw it) |
| Follow output | `pi-famulus tail <id>`, `pi-famulus log -f <id> [--stderr]` |

Ids are fuzzy (unique prefix/suffix/near-miss). State directory: `~/.pi/agent/pi-famulus/` (`PI_FAMULUS_HOME` / `--home`).

## Install

Install `pi-famulus` with optional dependencies enabled (`pi install npm:pi-famulus`). The main package automatically selects the matching Linux/macOS/Windows x64/arm64 native package and exposes the CLI on its npm bin path; `npx pi-famulus --help` is a quick check. No compiler or separate binary download is needed. See the [README](../README.md#quick-start).

### Source build / separate manager

```bash
cd manager && cargo build --release
mkdir -p ~/.pi/agent/pi-famulus/bin
# Use `install` (or cp→mv) so the path gets a new inode. Overwriting the
# existing file in place invalidates macOS's code-signing cache and the next
# exec is SIGKILL'd (`killed`, exit 137) even when `codesign -vv` still says valid.
install -m 755 target/release/pi-famulus ~/.pi/agent/pi-famulus/bin/pi-famulus
export PATH="$HOME/.pi/agent/pi-famulus/bin:$PATH"
```

If you already hit `killed` after a reinstall, fix with another atomic replace (same `install` line above), or `cp …/pi-famulus …/pi-famulus.new && mv …/pi-famulus.new …/pi-famulus`.

**One-time name transition:** switching installation names is a breaking change, not an in-place upgrade. Wait for work to finish or stop it, close the sessions using the previous installation, and wait for its daemon to exit. Reinstall at the paths above and migrate **configuration only** to `~/.pi/agent/pi-famulus/config.json`, updating explicit paths and environment overrides, then reopen sessions. Do not move the runtime state/history tree: records contain absolute output/transcript paths, and moving a directory does not rewrite them. Keep previous history separately if needed.

**Subsequent same-name upgrades while pi sessions run work:** just `install` the new binary. A running daemon notices within a few seconds and upgrades itself in place (see [`upgrade`](#upgrade)); `pi-famulus upgrade` does it now and reports the result. Nothing running is interrupted and no pi session needs a restart; reload or reopen pi sessions only when you also want the new extension code. A `/reload` that loads a different extension version stops the session's running work, like reopening it; a `/reload` with the same version keeps that work running and keeps the extension code already loaded. `/famulus` shows which versions a session runs. This applies to compatible builds under the same name and home, not the one-time transition above.

The extension prioritizes executable config `managerPath`, executable `PI_FAMULUS_MANAGER_PATH`, the exact-version native npm package (then the same version in the user cache when no usable exact-version package is found), this home/bin path, then executable PATH. The npm CLI runs that same native package. Restart sessions when changing installation method/binary location; the daemon's in-place monitor follows its current path, not a different package's executable.

## Global options

| Flag / env | Meaning |
|---|---|
| `--home <dir>` | State directory for this invocation |
| `PI_FAMULUS_HOME` | Same, if `--home` is omitted |
| (default) | `~/.pi/agent/pi-famulus` |
| `--no-pager` | Never page output (see below) |
| `PI_FAMULUS_PAGER`, then `PAGER` | Pager for listings on a terminal; `cat` = none, empty = falls through |

Priority: `--home` > `PI_FAMULUS_HOME` > default.

**Pager.** On Unix, when stdout is a terminal, `sessions`, `ls`, `show`, `stats`, `top --once` / `top --json`, and `agent` / `events` / `log` without `-f` go through a pager, like git: `PI_FAMULUS_PAGER`, else `PAGER`, else `less`. An empty value is treated as unset and falls through to the next choice, so `PI_FAMULUS_PAGER=` lets `PAGER` take over. A bare `less` runs as `less -FRX`, on top of any `LESS` you set, so output that fits one screen prints and returns at once; a pager given with its own arguments runs as given. `cat` (from either variable) disables paging outright. Piped or redirected output is never paged, so scripts see plain text. Windows does not page these commands yet.

Layout under home:

```
manager.sock
manager.pid
manager.lock           # held by the running daemon for its whole lifetime
manager.spawn.lock     # held by a client while it spawns the daemon
manager.log
events.jsonl           # daemon.start / shutdown / upgrade, session.gc, capacity.changed
agents/<child_id>.json # hosted child control records; agents/prompts/ their system prompts
agents/sessions/       # hosted children's pi session files
claimed-sessions.json  # child session files a user's pi has opened
trash/                 # session directories and control records being deleted; a held- one is kept
session-migration.json # only while older child sessions are still being moved
config.json            # optional
sessions/<session_id>/events.jsonl
sessions/<session_id>/owner.json                   # written by the extension: the process that owns the session
sessions/<session_id>/tasks/<task_id>.{json,output,stderr}
sessions/<session_id>/agents/<child_id>.{json,jsonl}   # written by the extension
```

## Mesh identity and LAN connectivity

Mesh files live in `messaging.stateDir/mesh/` (mode 0700). Fingerprints are lowercase hex SHA-256 of the device or root DER SPKI (64 characters). Once mesh keys exist on disk, any running `pi-famulus` instance automatically starts the mesh on `0.0.0.0:7447`, detects and records host & peer IPs (`mesh-peers.json`), and discovers LAN peers via UDP multicast `239.255.74.47:7447`.

```bash
pi-famulus mesh init [--name NAME]            # alias: create
pi-famulus mesh invite [--ttl 24h] [--json]   # self-contained token (LAN IPs + optional relay)
pi-famulus mesh join <token|'-'> [--name NAME]  # '-' reads stdin; an argument is stored in shell history
pi-famulus mesh status [--json]               # identity, advertised addresses, relay, one row per peer device
pi-famulus mesh pubkey [--format text|hex|der] [--out PATH]
pi-famulus mesh peers ls|add|rm [ADDR]        # manage configured/recorded peers
pi-famulus mesh reconnect                     # wake mesh dialers & relay immediately
pi-famulus mesh relay set <url> --pin <hex> [--transport rpk|https|ohttp] [--ohttp-relay <url>] [--ohttp-gateway <url>] [--ohttp-streaming auto|chunked|poll]
pi-famulus mesh relay clear                   # remove relay config & hot-reload
pi-famulus mesh export-root <path|'-'> [--passphrase-file FILE] [--demote]
pi-famulus mesh import-root <path|'-'> [--passphrase-file FILE]
pi-famulus mesh transfer-root <peer>            # live 2-phase root transfer over mTLS
pi-famulus mesh demote-root --yes               # demote local root to member (preserves trust)
pi-famulus mesh rename [<name|fingerprint>] <new-name>   # root only; with one argument, this machine
pi-famulus mesh revoke <name|fingerprint>
pi-famulus mesh revoke --invite <id>
pi-famulus mesh leave --yes [--forget-root] [--force]
```

`mesh invite`, `mesh rename` and `mesh revoke` write the root's registry, and the root's running daemon takes the change within a moment. It keeps its links and its listener: an invite changes nothing for the machines that are linked, a rename reaches them over the links they have (see [Device names](#device-names)), and a revocation closes the root's link to the revoked device and no other. A change of the identity itself, as `mesh init`, `mesh join`, `mesh leave`, `mesh import-root` and `mesh demote-root` make it, closes every link of that machine; its daemon opens them again under the identity it then has, if it has one.

An address, for `mesh peers add` and in the invite that `mesh join` reads, is a host and a port: an IPv4 address (`192.168.1.5:7447`), an IPv6 address in brackets or without them (`[fd7a::1]:7447`, `fd7a::1:7447`, and `fe80::1%en0:7447` for a link-local address with its interface; in brackets the interface has to be given as a number), or a host name of ASCII letters, digits, hyphens and underscores (`castle.local:7447`). `mesh peers add` refuses anything else. `mesh join` leaves such an entry of an invite out and says how many it left out.

Passphrases are read from the TTY without echo, from stdin, or from `--passphrase-file`. Export refuses passphrases shorter than 12 characters and never writes into the identity directory. Passing `--demote` to `export-root` (or running `demote-root --yes` separately) demotes the local root to a regular mesh member while preserving its device key and `mesh-trust.json`; for live clusters, `transfer-root <peer>` performs a two-phase transfer over mTLS (promoting the peer before demoting the local root) and requires the daemon to be running. The machine that becomes the root keeps the links it has; it closes its link to a device that the registry it was handed revokes, and that device is refused when it dials again. If it cannot read that registry at that moment, it closes no link then, and says so in its log; the link of a revoked device ends when the registry next changes. If `transfer-root` times out or fails after sending, run `pi-famulus mesh status --json` on both nodes first to check `mesh.is_root` and `mesh.mesh_id`; if the target already holds root, run `pi-famulus mesh demote-root --yes` on the old root instead of retrying against a different peer. `mesh status` displays the negotiated TLS key-exchange group (`kx`, e.g. `X25519MLKEM768` or `X25519`) and measured Ping/Pong latency (`rtt`, `<1ms` or `Nms`) for the relay and each live peer (`tls_kx` and `rtt_ms` in `--json`). Revocation is immediate at the root; other members do not receive revocation notices and may accept the device until its current credential expires (7 days by default), while later renewal bundles omit it.

### Device names

A device has one name in its mesh. `mesh status` shows it for this machine (`identity:`) and for each peer, `agents` and `pi-famulus top` show it as the machine of a session, and `--machine` takes it. The device gets the name when its machine runs `mesh init` or `mesh join`: `--name`, else `messaging.name`, else the hostname without one trailing `.local` (`Cube.local` gives `Cube`). The name is part of the credential the root signs for the device, so only the root can change it. A name is 1 to 255 bytes long and holds no control characters or line breaks: `mesh init`, `mesh join` and `mesh rename` refuse any other, and a root does not admit a device that asks to join under one. A machine shows the first 64 characters of a name.

`pi-famulus mesh rename <device> <new-name>`, run on the root, renames a device. `<device>` is its current name (case is ignored) or its fingerprint, either in full or as many leading characters as tell it apart, such as the 12 that `mesh status` and `mesh peers ls` show. With one argument, `pi-famulus mesh rename <new-name>` renames the root itself. On any other machine the command changes nothing and prints the command to run on the root, with its arguments quoted for a POSIX shell.

```bash
pi-famulus mesh rename leaf.local leaf     # on the root
```

The root writes the new name to its registry and prints `renamed <fingerprint> from <old> to <new>`. The rest is done by the root's daemon:

- It reads the registry again within a moment and keeps its links and its listener as they are. It shows the device under the new name from then on, and issues it a credential under that name over the link the device has, as it does for a renewal. The device stores it and shows it to every machine it is linked to, and each of them calls the device by the new name from then on. No machine reconnects, and this takes a few seconds.
- A renamed root issues its own credential in the same way and shows it to its peers over the links they have.
- A device that is offline, or has no link to the root, is issued its credential at the same time. The root sends it to the machines it is linked to, and they pass it on to theirs. A machine that holds it shows the device under the new name: at once on a link to the device that is open, and otherwise as soon as the device links to it. The device itself takes the name when the credential reaches it: from a machine it is linked to while the credential is being passed on, or on its next link to the root. One that reaches the root only through a relay gets it with its next renewal, within three and a half days.
- A rename made while the root's daemon is stopped takes effect when the daemon starts. A device that has no link to the root then is issued its credential in the root's first renewal round, within a minute.

The device's sessions follow it: `agents` lists them under the new name and `--machine <new-name>` selects them, while the old name is no longer a known machine. (`--machine leaf.local` still finds a device renamed to `leaf`, by rule 2 of the `--machine` rules.) `mesh peers ls` goes on showing the name a device had when it last opened a link to this machine.

A name that another device has is accepted, as it is by `mesh join`, and the command prints a note. A machine that is linked to both devices labels each `name#` plus the first 8 characters of its fingerprint. Each of the two shows the other under the plain name, and `--machine <name>` typed on either selects the other; its own sessions then answer to its `name@host` identity. The note also comes when the new name differs from another device's only in case or in one trailing `.local`: `--machine` ignores both, so only the exact spelling tells such names apart.

The command fails and changes nothing when no device fits `<device>`, when more than one does (it lists them with their fingerprints; pass one of those), when the device already has the name, when it is revoked, and when the new name is empty, longer than 255 bytes or holds a control character or line break.

A renamed device still holds the credential it had before, and that one stays valid until it expires, at most seven days after it was issued. A machine names a device after the newest credential it holds for it. The root goes by its registry, also for a member it has no link to. Any other machine holds the credentials the root has issued since that machine's daemon started, as far as they have reached it, and shows the new name whichever credential the device presents. A machine that does not hold the later credential shows the name in the one the device presents. A machine other than the root lists a device it has no link to under the name it has on record for it, until that device links to it. A device that presents its earlier credential, which takes a state directory restored from a backup or modified software, is therefore shown there under its former name, until that credential expires or the later one arrives. A name in `mesh status` is not proof of which device it is when another device had that name within the last seven days: compare the fingerprint, which `mesh status --json` and `mesh peers ls` show.

A machine that runs an older version goes on showing a renamed peer under its old name until its link to that peer is next opened. A renamed device that runs an older version takes the new credential all the same, but shows `messaging.name` on the `identity:` line of its own `mesh status`.

A device that runs an older version does not check the name it joins under. If that name breaks the rule above, its `mesh join` still reports success, but the root does not admit it: `mesh status` on the device never shows a connected peer, and nothing there says why. The root's log (`pi-famulus log` on the root) has a line `intercom mesh: root refused mesh admission of <fingerprint>: <reason>`, with the device's fingerprint and the part of the rule the name breaks. The invite is not used up. On the device, run `pi-famulus mesh leave --yes` and then `pi-famulus mesh join --name <name>` with the same invite, before it expires.

### Two-step LAN walkthrough

On the root machine:

```bash
pi-famulus mesh init --name root
pi-famulus mesh invite --ttl 24h > invite.txt
```

Transfer `invite.txt` securely to the second machine (the token is a secret and embeds the root's LAN addresses and any configured relay):

```bash
pi-famulus mesh join - --name leaf < invite.txt
```

Both `pi-famulus` daemons auto-start the mesh on `0.0.0.0:7447` (explicit error on bind conflict), discover/exchange endpoints, and connect automatically. Verify status with:

```bash
pi-famulus mesh status
pi-famulus status --json | jq '{messaging, network}'
```

### Reading `mesh status`

`pi-famulus mesh status --help` prints the same explanation.

```text
identity: leaf.local (member, fp=eabf1bf522c7, expires in 6d23h)                      # 1
mesh:     active (listen: 0.0.0.0:7447, lan-discovery: active)                        # 2
addrs:    192.168.50.169:7447, 100.81.185.54:7447                                     # 3
relay:    off (not configured)                                                        # 4
peers:    3 devices, 2 connected, 1 unidentified address                              # 5
  cube              connected-outbound  192.168.50.175:7447  kx=X25519MLKEM768  rtt=13ms
  minis             connected-inbound   192.168.50.197:7447  kx=X25519MLKEM768  rtt=49ms
  castle            backoff             192.168.50.248:7447 (+3 more)  err=connect timed out
  -                 backoff             192.168.50.9:7447  err=Connection refused (os error 111)
remote:   54 session(s)                                                               # 6
```

1. `identity`: this machine's name, whether it is the mesh root or a member, the first 12 characters of its device fingerprint, and when its credential expires.
2. `mesh`: `active` or `inactive`, the address it listens on, and whether LAN discovery runs. When it is inactive, a `mesh err` line gives the reason.
3. `addrs`: the addresses this machine tells its peers and writes into invites: those its listener is bound to, which for `0.0.0.0` are IPv4 addresses (see [`mesh.listen`](config.md#messaging-bridge-settings)). Addresses that no other machine can reach are left out: `198.18.0.0/15` (the range fake-IP proxy tools put on a local TUN device) and container or VM bridges. On Linux a bridge counts as one when no hardware interface is below it (`docker0`, `br-…`, `cni0`, `podman0`, `virbr0`), and `veth…` interfaces go by name; on macOS and the BSDs the interface name decides (those names, `vmnet…`, `vnic…`, and `bridge100` and up). An address that `mesh.listen` names is told whatever it is; a name there is told as written, followed by the address it led to when these rules keep that address. Naming one there is the only way to advertise an address these rules leave out, and it has a cost: the daemon then listens only on that address. It stops accepting connections on every other interface and advertises none of their addresses, and no setting keeps `0.0.0.0` and adds one address to the list. A proxy TUN on another range, or a bridge with an unusual name on macOS, is not recognised and stays in the list; peers then show that address as one that fails. `mesh invite` works out the addresses of an invite without asking the daemon: the invite carries no address when the daemon listens on a port the system chose (port `0` in `mesh.listen`), and a name that does not resolve where the invite is made is carried as written, with a note on stderr.
4. `relay`: `off` when no relay is configured; otherwise `starting`, `connected`, `retrying` or `disabled` (`offline` while no daemon runs), with the URL and the key pin. A `relay err` line gives the reason.
5. `peers`: how many devices are known and how many are connected, then one row for each device with its name, state and address. A connected device shows the address of its link. A device that is not connected shows the address being dialled, or else the one that is retried next, and `(+N more)` for the other addresses recorded for it. An address heard in a LAN beacon or added with `mesh peers add`, where no device has answered yet, is counted as unidentified and listed as `-` after the devices; it gets a name as soon as a device answers there.
6. `remote`: the sessions on other machines that this one can reach.

| State | Meaning |
| --- | --- |
| `connected-outbound` | Linked; this machine dialled the address shown. |
| `connected-inbound` | Linked; the peer dialled this machine. The address is the one recorded for the peer at the IP the link comes from. |
| `connecting` | A dial to the address is in progress or about to start. |
| `backoff` | The last dial failed, or the peer answered and no link was kept; `err=` says why. It is retried after a wait that starts at one second and grows to about 30 seconds while the address cannot be reached. An address whose key gives no pin is not connected to and not retried; `err=` says how to forget it. |
| `standby` | Not dialled, because the device is linked through another of its addresses. |
| `disconnected` | The link ended; the address is dialled again shortly. |
| `self` | The address leads back to this machine. It is not retried until the mesh restarts. |
| `offline` | No daemon is running; the row comes from the peer book. |

`kx=` is the TLS key exchange of the link (`X25519MLKEM768` or `X25519`) and `rtt=` the round trip of the last ping (`<1ms` or `Nms`).

`mesh status --json` prints one row for each address instead of one for each device, with the same states: `peers[].state`, `reason`, `retry_at_ms`, `all_addrs`, and `remote_ip` for a connected device. A row in `backoff` without `retry_at_ms` is not retried: its key is neither a device fingerprint nor a public key, which only a `mesh-peers.json` that was edited by hand can hold, and no dial can be pinned to it. Addresses that peers recorded from an older version stay in `mesh-peers.json`. They are still dialled while their device is not connected, and each one shows why it fails. `pi-famulus mesh peers rm <addr>` forgets the device recorded with that address, with all its addresses; it is recorded again when it next connects, and peers that still hold the old addresses may pass them on again. `<addr>` is an address as `mesh status` shows it, or the IP a device last linked from; a name or a fingerprint is not taken for a device to forget. When the peer book cannot be changed, the command says why.

## Messaging status

Messaging is always on under Linux and macOS; there is nothing to enable. Without a mesh identity and without a relay it reaches the sessions on this machine only: `pi-famulus status --json` reports `messaging.state` as `"localOnly"` with `mesh_state` `"inactive"` and no `error`, and `pi-famulus doctor` reports the bridge as `ok` and names `pi-famulus mesh init` and `pi-famulus mesh join` as the way to reach other machines. An `enabled` key left in `config.json` is ignored, whether it is `true` or `false`, and `pi-famulus config get messaging.enabled` and `pi-famulus config set messaging.enabled <value>` fail with a message that the key was removed. Earlier versions read `"enabled": false` as off, so a machine upgraded with that key runs messaging afterwards, and joins the mesh or connects to the relay if it has a mesh identity or a `relay` section; set `localOnly: true` before upgrading to keep it off the network. Mesh identity is under `stateDir/mesh/`. `server` / `token` / `tlsInsecure` left in `config.json` are not a connection either: they are parsed, ignored and never dialed, and `pi-famulus status --tools --json` reports the ones that are set in `"legacyRelayIgnored"` (see [messaging bridge settings](config.md#messaging-bridge-settings)). Set `localOnly: true` when only same-machine messaging is required.

`pi-famulus status --json` exposes `messaging` and `network` (`mesh`, `relay`, `peers`, `remote_sessions`). `/famulus` and `pi-famulus top` (`5 network` tab) display live mesh/relay state and errors.

`pi-famulus send [--reply-to <session-id>] <to> [message...]` sends from the plain local CLI identity; the removed `--as` flag cannot impersonate a session or endpoint. Registered integrations send only as their bound session. Webhook rows are receive-only targets marked `plaintext: true`: use the exact `webhook/<name>` ID, or `webhook/<name>@<machine>` to choose a particular host. Bare and partial names never select a webhook. A successful webhook send adds `last_hop=unencrypted` on the CLI (`last_hop: "unencrypted"` in MCP results); even HTTPS to the webhook is outside the end-to-end mesh link. For a webhook hosted by a mesh peer, `accepted` means the host queued the POST, not that the endpoint received it; the final outcome is reported as a delivery receipt.

`send` prints `<message-id> <status>`. `pi-famulus message <message-id>` asks the running daemon for the latest status it has recorded for that message and prints it the same way, for example `6f1c… read`, with `last_hop=unencrypted` appended for a webhook. For an id it has no record of, the command prints `unknown message id` on stderr and exits 1. It needs a running daemon and does not start one. How long a record exists depends on the message:

- Most messages are tracked in the daemon's memory. A status is kept for 10 minutes after it last changed, or for up to 24 hours from the moment it became `held`, and it does not survive a daemon restart or an in-place upgrade. At most 4096 messages are tracked this way. Once that many are, each new message drops the tracked message that reached a final status (such as `read`, `refused`, `expired` or `dropped`) longest ago, so a final status can be gone before its 10 minutes are over; if none has a final status, the new message is refused with `receipt history capacity reached`.
- Two kinds of webhook message are recorded on disk instead, in `<stateDir>/mesh/device-ingress.sqlite3`, and are still answered after a restart: a message that a webhook endpoint posted into a session on this machine, and a message sent through the relay to a webhook on another machine. Such a record is removed once 7 days have passed since its message expired. A posted message expires 60 seconds after it was posted. A relayed send expires when the endpoint's listing or this machine's mesh credential does, and at the latest 7 days after it was sent. The daemon removes such records when it starts and then once an hour, with or without a `relay` configured, so a record can stay for up to an hour past those 7 days.

### `agents`

```text
pi/0199aaaa-…   review     idle   castle       /home/me/src/app
pi/0199bbbb-…   build      busy   minis        /Users/me/src/app
claude/7c1e…    notes      idle   leaf.local   /Users/me/notes
```

`pi-famulus agents [QUERY] [--machine NAME] [--harness NAME] [--cwd DIR] [--offline] [--json]` lists the agent sessions this machine can message: its own and those of the other machines. The columns are tab-separated, with no header: id, name, status, machine, working directory. The machine is the device label of the machine the session runs on. This machine's sessions show its own label, or `-` when it is not part of an active mesh. A session known only through the relay is owned by a device fingerprint: it shows that peer's label when the device is also a linked mesh peer, and otherwise the first 12 characters of the fingerprint.

`QUERY` keeps the rows whose id, name, working directory or (for a remote row) machine contains it, ignoring case. `--harness` keeps one harness, such as `pi`, `claude` or `codex`, `--cwd` the sessions at or below a directory, and `--offline` adds sessions that are not running. `--json` prints the rows as the daemon holds them, with no machine column: a remote row carries `machine_id` and `machine_name`, and a local row usually carries neither.

The daemon cuts a very large directory to a size budget and marks its reply `truncated`; a Codex thread list cut at its own byte budget marks it too. `agents` and `session list` then print `note: the session list is truncated; some sessions are not shown` on stderr. `send` accepts a session id but not a name, and lists the visible matches when it refuses one. A `--machine` name that no listed row carries is reported as unresolvable because the list is truncated, not as an unknown machine.

A loaded Codex thread whose read fails, or answers with something other than that thread, during a refresh of the list keeps the row it had and is read again on its own: at the next refresh, then 20s and 40s later, then every 60s.

<!-- deferred: a bound on the time the reads of one refresh may take | impact: with four or more loaded threads whose `thread/read` hangs to its 8s timeout, the refresh is cancelled at 30s before any backoff is noted, so the list stops updating and is retried every 5s | trigger: a report of a stale Codex list with threads that do not answer -->

A target that is a session id of a kind the daemon issues (`pi/…`, `claude/…`, `codex/…`, or a relay endpoint's `webhook/<name>`) names that session or fails; it is never matched against names. It may be qualified as `<id>@<machine>`: an id holds no `@`, so the first one starts the machine label, which may hold more (`user@host`). `send`, idle subscriptions and the MCP `session_status` and `stop_session` tools all follow this. Anything else resolves as a name, including a name that contains `/`, such as a branch name; in a target that does not start with a session id, `name@machine` splits at the last `@` for a `send`. An idle subscription, `session_status` and `stop_session` match such a target whole, as a name.

<!-- deferred: address a session whose name holds `@` by that name wherever the daemon splits the target itself (a plugin send; an MCP send when the name also holds `/`) | impact: the name is read as name@machine and the send fails as an unknown session; the session id still works | trigger: a report of a session that cannot be reached by its name -->

`--machine NAME` keeps the sessions of one machine. The same rules apply wherever `--machine` is accepted (`agents`, `status`, `session list`, `session add`, `workspace list`, `workspace add`, `workspace rm`):

1. A label spelled exactly as given wins.
2. Otherwise case is ignored, and so is one trailing `.local` on either side: `Minis.local`, `minis.local` and `MINIS` all name the device `minis`, and `leaf` names `leaf.local`.
3. If that matches more than one machine (devices `box` and `Box.local`, asked for `BOX`), the command fails and names the candidates. Spell one of them exactly.
4. If it matches none, the command fails with `no machine named 'NAME'` followed by the machines it knows.

Both failures exit 1 and print nothing on stdout. A known machine with no sessions prints nothing and exits 0. Known machines are this one, the mesh peers the daemon has a link to, and every machine that owns a listed session; a peer that is offline is unknown until it connects again. This machine also answers to the `name@host` identity that `status --tools` shows as `machine`.

Devices that share a name are labelled `name#` plus the first 8 characters of their fingerprint, such as `box#1a2b3c4d`. The bare name is tried last: it selects the device when only one carries it, and otherwise fails as in rule 3 and lists the full labels. A device shown by a short fingerprint is named by those 12 characters or by the whole fingerprint, and a linked peer also by its whole fingerprint. If a peer has the same label as this machine, `--machine <label>` selects the peer, and this machine's own sessions are then reached with its `name@host` identity.

## Herdr-backed commands

Herdr is an optional session host. The daemon, `agents`, `send` and `session list` keep working when Herdr is missing. Creating workspaces, starting agents and typing into a pane need a running Herdr on the machine they act on.

Need Herdr on the target machine:

- `workspace list` / `add` / `rm`
- `session add` / `rm` / `prompt` / `keys` / `read` / `wait`

Work without Herdr:

- `agents`
- `session list` (prints no panes)
- `send`
- `notify-idle` / `idle-status` (they need the local daemon; see [Idle subscriptions](#idle-subscriptions))
- `status --tools` (reports Herdr as not installed or not running)

Constraints:

- If Herdr is not running, Herdr-backed commands fail with `herdr not available on <machine>`. The daemon does not start Herdr.
- `session prompt`, `keys`, `read`, `wait` and `rm` fail with `session <id> is not in a herdr pane` when the listed session has no pane.
- `session add` and `workspace add` start `pi`, `claude` or `agy` (Google Antigravity CLI), and only through Herdr. There is no fallback that spawns those processes itself. With `--machine` naming another machine, only `pi` and `claude` are accepted.
- `agy` does not register as a messaging session. The add command waits about 10 seconds for a registration, then returns the Herdr pane ID. The `session` commands accept that ID; `send` to it fails with `unsupported session harness`.
- In a folder `agy` has not seen before, it can stop at its question whether to trust the folder. `session add` still succeeds: answer in the Herdr pane, or use `session read` to see the question and `session keys` to send keys to it, both with the returned pane ID.
- When `session add` or `workspace add` starts an agent, `--name` is also the agent's name in Herdr, for `pi`, `claude` and `agy` alike. Herdr accepts a lowercase letter followed by up to 31 lowercase letters, digits, `-` or `_`, and the name must be unique among its live agents. `pi` and `claude` also get it as their own `--name`, unless the arguments after `--` already set one; `agy` has no such flag.
- `send` goes through the messaging bridge, not through Herdr, and is not a fallback for `session prompt`.

```bash
pi-famulus session list
pi-famulus session prompt --until idle --timeout 2m pi/my-session "hello"
pi-famulus workspace add --name demo --cwd /tmp/proj --agent pi
pi-famulus session add --name demo-agy --cwd /tmp/proj --agent agy -- --mode plan
```

## Idle subscriptions

Observe an agent becoming idle without confusing availability with task completion.

`notify-idle` creates a one-shot watch and returns immediately. It needs the local daemon, not Herdr. `idle-status` looks up one result; it is not a wait loop. Targets may be local or remote if their owning daemon advertises support. A remote watch needs a daemon that supports idle watches on the other machine and an admitted mesh link; a pi target needs a plugin that advertises `idle_state_v1`.

```bash
pi-famulus notify-idle <to> --from <session-id>
pi-famulus idle-status <subscription-id>
```

`<to>` is an exact session ID or a unique name. `--from` is a local watcher session ID, not a webhook endpoint shortcut; in a Codex shell it defaults to `codex/$CODEX_THREAD_ID`. Each command prints the subscription UUID, the current state and the delivery mode. There is no direct peer subscription fallback when the local daemon is absent.

Delivery modes:

- `native`: a real native Claude request registered an outstanding UUID.
- `pi_push`: a connected local pi watcher that advertises `idle_state_v1` can receive the observation.
- `query_only`: use `idle-status` or MCP `idle_status`; no in-thread push is promised. Codex, and CLI or MCP calls that use a Claude watcher ID, get this mode: supplying the ID does not register Claude's native outstanding request.

Constraints:

- Watches are in memory, one-shot, and expire after 12 hours. The limits are 32 pending per daemon and 4 per watcher. Terminal lookup records and replay protection are bounded and do not survive a restart.
- `subscribed` means pending. `idle`, `exited`, `unavailable` and `expired` are terminal results, not success or failure of an assigned task. A transport disconnect or an absent snapshot alone does not prove a graceful exit.
- Local state is observed every 250ms and must stay idle for at least 750ms before the watch is fulfilled. Busy and waiting do not count. Native Claude handles its own lifecycle; `shell` also counts as idle, `waiting` does not.
- `remoteMessages: "refuse"` rejects remote subscription admission. The running daemon's configuration decides this.
- Peer observations grant no user permission and do not require an automatic reply. An idle result does not change any message's delivery or read status.

Plugin and MCP equivalents: pi's `SendMessage` accepts `notify_when_idle: true`, with or without `message`. With both, it sends the body first and subscribes second; a subscription failure never rolls back that send, so do not resend the body merely to retry the watch. MCP backends that support idle watches expose `notify_when_idle({from,to})` and `idle_status({subscription_id})`; older backends omit the tools. Read the returned delivery mode instead of assuming a notification will enter a model session.

```bash
pi-famulus notify-idle review --from codex/my-thread
# prints: <subscription-uuid> subscribed query_only
pi-famulus idle-status <subscription-uuid>
# later prints: <subscription-uuid> idle query_only
```

Use `agents` to discover targets before subscribing.

## Quick reference

```bash
pi-famulus status [--json]
pi-famulus sessions [--json]
pi-famulus agents [QUERY] [--machine NAME] [--harness NAME] [--cwd DIR] [--offline] [--json]
pi-famulus ls [-a] [--session PREFIX] [--cwd DIR] [--since DUR] [--json]   # alias of list
pi-famulus show <id> [--json]
pi-famulus top [--once] [--interval DUR] [--session PREFIX] [--cwd DIR] [--json]
pi-famulus attach <child-id>   # needs a terminal; opens top on that hosted subagent
pi-famulus stats [--by agent|kind|agent,kind] [--session PREFIX] [--cwd DIR] [--since DUR] [--json]   # --by defaults to agent
pi-famulus agent <ch_id> [--full] [-f]
pi-famulus events [-f] [--session PREFIX] [--id ID] [--since DUR] [--json]
pi-famulus log [-f] [-n 100] [ID] [--stderr]
pi-famulus tail <ID> [-n 100] [--stderr]
pi-famulus output <id> [-f] [--max-bytes N]
pi-famulus wait <id> [--budget-ms 20000]
pi-famulus completion --shell <bash|zsh|fish>
pi-famulus config get max-load
pi-famulus config set max-load <count>
pi-famulus stop <id>
pi-famulus kill-session <session_id>
pi-famulus start [--session cli] [--kind shell|monitor] [--cwd DIR] [--timeout-ms N] [--background] '<cmd>'
pi-famulus doctor
pi-famulus upgrade
pi-famulus shutdown
pi-famulus daemon [--foreground]
```

Ids: `sh_…` shell, `mon_…` monitor, `ch_…` agent (subagent child), `run_…` subagent run. Every command that takes an id accepts it **fuzzily**: exact, a unique prefix/suffix/substring (`e1351cb1`, `mon_e135`), or a unique near-miss within edit distance 2 (`cmon_…` → `mon_…`); a fuzzy match prints `note: resolved '…' → '…'` on stderr. Ambiguous input lists up to five candidates. An unknown id prints one line with the closest known id: `unknown id 'x' (did you mean 'y'?)`.

Durations (`--since`): `500ms`, `30s`, `10m`, `2h`, `1d` (a bare number is seconds).

### Which commands start the daemon

| Starts the daemon when none runs | Never starts it |
|---|---|
| `ls`, `output`, `wait`, `stop`, `kill-session`, `start` | `status` (stderr: `pi-famulus: pi-famulus is not running`, exit 1), `sessions`, `show`, `stats` and `top` (read the disk instead), `attach` (needs a terminal and a running daemon; it does not start one), `agent`, `events`, `log`, `tail`, `completion`, `config`, `doctor`, `upgrade`, `shutdown` (stdout: `pi-famulus is not running`, exit 0) |

A daemon started this way exits again ~5s after its last client leaves (§3.2).

Output is pipe-friendly: when the reader goes away (`… | head`), the CLI exits quietly with status 0.

### Shell completions

Generate a dynamic completion script for bash, zsh, or fish with `pi-famulus completion --shell <shell>`. Install the returned script using the convention for your shell; keep `pi-famulus` on `PATH` because the script asks it for candidates as you type.

---

## Inspection

### `status`

```text
version:  0.1.0+066598ae00 (protocol 5)
pid:      4321
binary:   /Users/me/.pi/agent/pi-famulus/bin/pi-famulus
uptime:   13m23s
agent slots: 1/8 used
  test-suite: 0/2 used
  test: 0/2 used
  build: 0/8 used
  lint/type: 0/8 used
  other: 1/8 used
  git: 0/8 used
  read/search: 0/8 used
sessions: 2 (1 connected)
tasks:    3 running, 8 finished (shells 2/5, agents 1/3)
agent tokens: 8200 input / 460 output (cache read 6100 / write 280)
```

The version carries the commit the binary was built from, so two builds of 0.1.0 differ; `unknown` for a build outside a git checkout. `binary` is the daemon's file, the one an [`upgrade`](#upgrade) execs, which is not necessarily the CLI you ran. Counts include agents (running/finished shells and agents are also shown separately). `agent tokens` sums provider-reported cumulative child usage. If a retained agent record lacks a counter (as in older records), that aggregate is unavailable rather than treated as zero. `input` is exactly provider `usage.input`; `cache read` and `cache write` are separate counters (`usage.cacheRead` / `usage.cacheWrite`), not included in input. Records refresh as child messages finish, and the extension also appends absolute totals in `agent.usage` events for readers of the shared event stream. Human-readable `output tok/s` is cumulative output tokens divided by observed LLM message-in-flight milliseconds; it is omitted until an LLM interval is observed. In `--json`, `agent_tokens.output_tokens_per_second` is `null` until then; cache counters are `tokens_cache_read` and `tokens_cache_write`. `--json` prints the protocol `status` response plus `agent_counts` and `agent_tokens`. With no daemon: `pi-famulus: pi-famulus is not running` on stderr, exit 1 (also with `--json`).

`sessions:` counts the sessions in daemon memory, where at most 512 disconnected ones without live work are kept. In `--json`, `session_counts` has those numbers, and `sessions` is not necessarily all of them: it is cut to a size budget, connected sessions first, and `sessions_truncated: true` says so. A `session.gc` event carries `removed_count` and a sample of at most 10 ids in `removed` (`truncated: true` when there were more).

### `sessions`

```text
SESSION   PI_PID STATE     CWD         SINCE    LAST_SEEN RUNNING TASKS AGENTS
0199aaaa  81234  connected ~/src/app   14:02:11 now       2       7     1
```

Connected sessions only (a gone session is listed while it still runs something). When a pi session exits, it leaves the listings at once; its files stay on disk until [retention](#retention-and-caps) removes them, so `agent` and `events --session` still reach it, and are then deleted. A finished task's own record and output reach `show` for only `finishedTaskRetention` (see below), which can be shorter. `SESSION` is the shortest unique prefix, at least 8 characters. `RUNNING` counts running tasks and agents; a record that says an agent is running while its session is gone is not counted (it cannot be alive).

### `ls` / `list`

```text
$ pi-famulus ls
ID           KIND    SESSION   CWD        STATUS    TIME     DUR    CPU   CORES NOW  SAMPLE   EXIT    REASON       TITLE
sh_3f2a91c0  shell   0199aaaa  ~/src/app  running   14:03:22 1m04s  -     -     -    -        -       -            npm test
ch_9a41c7e2  agent   0199aaaa  ~/src/app  running   14:02:50 3m10s  -     -     -    -        -       -            review (worker) m1

$ pi-famulus ls --all
ID           KIND    SESSION   CWD        STATUS    TIME     DUR    CPU   CORES NOW  SAMPLE   EXIT    REASON       TITLE
sh_3f2a91c0  shell   0199aaaa  ~/src/app  running   14:03:22 1m04s  2.1s  0.0   0%   14:04:18 -       -            npm test
ch_9a41c7e2  agent   0199aaaa  ~/src/app  running   14:02:50 3m10s  -     -     -    -        -       -            review (worker) m1
sh_51d0c3aa  shell   0199aaaa  ~/src/app  completed 14:01:40 41s    2m28s 3.6   -    -        0       exited       cargo test
mon_e1351cb1 monitor 0199aaaa  ~/src/app  killed    14:01:10 30s    0.0s  0.0   -    -        SIGTERM  stopped:tui  tail -f log
ch_7d0e22a1  agent   0199aaaa  ~/src/app  failed    14:00:05 12s    -     -     -    -        -       model-error  broken (worker) m1
```

By default only running work, anywhere (a live process is never hidden, even in a gone session). `-a`/`--all` adds the finished work of connected sessions; a gone session's finished work is reached by id (`show`) until its session's retention or the finished-task retention ends, whichever comes first. Running rows come first, then finished ones, each newest first. `TIME` is a task's start and an agent's **last transcript message** (a long-running agent that just spoke sorts as recent; its start is in `show`). Filters: `--session PREFIX` (session id prefix), `--cwd DIR` (that directory or below; agents use their session's cwd), `--since DUR` (TIME within). `--json` prints the rows in the same order as an array of objects (`id`, `kind`, `session_id`, `cwd`, `status`, `started_at`, `active_at` (= TIME), `ended_at`, `duration_ms`, `exit_code`, `signal`, `end_reason`, `title`, `running`, plus `pid`/`origin`/`backgrounded_at`/`run_id`/`error` when known, and a task's `work_kind`).

- `CPU` is a finished task's user + system CPU time. For a running task it is the latest best-effort cumulative process-group sample; `CORES` is lifetime average when finished and the sample's lifetime average while running. `NOW` is CPU used during the most recent ~2 s sample interval as percent of one core (a process group using several cores can exceed 100%). `SAMPLE` is the last successful sample time; `NOW=stale` means the latest sampling attempt failed, so no live percentage is reported. Live sampling reads visible Linux `/proc` group members or Darwin `proc_pidinfo` totals, is response-only (not persisted), and can miss descendants that exited between samples; it is unavailable on Windows. Finished measurements cover the command and every descendant waited for by its parent (pytest's xdist workers, a compiler under make), measured when the command exits. `-` means no sample/report yet, for agents, or when usage was not measured: a hard timeout (`--timeout-ms`) or stop past its 2s grace SIGKILLs the runner with the group. Never counted: processes that escaped the wait chain (`setsid`, `cmd &` never waited for, a worker orphaned because its parent died first). On macOS, a process that reaps children and then `exec`s loses their CPU (`make; exec foo` shows only `foo`). `--json` carries `cpu_user_ms`, `cpu_sys_ms`, `max_rss_kb` and (running tasks only) `live_cpu_user_ms`, `live_cpu_sys_ms`, `live_cpu_percent`, `live_cpu_sampled_at`, `live_cpu_stale`, and `live_rss_kb` (resident memory summed over the visible group members at the latest sample).
- `EXIT` is the exit code, a signal name (`SIGTERM`, `SIGKILL`, …), or `-`.
- `REASON` is the task's `end_reason` (see below), or an agent record's `end_reason`.
- `TITLE` is the command's first line (agents: `name (agent) model`), truncated by **display width** so CJK and emoji keep the table aligned: to the terminal width on a tty, to 60 columns otherwise.

`end_reason` values: `exited` (the process exited on its own, any code) · `timeout` (`timeout_ms` ceiling or a stop with reason timeout) · `stopped:tui` / `stopped:cli` / `stopped:tool` (a stop request, by who) · `rate-limit` · `session-end` · `manager-shutdown` · `manager-crash` (the manager died without shutting down, e.g. `kill -9`; its task was taken down with it, and the next daemon marked the record `orphaned`) · `shell-start-failed` (Windows: likely a Git Bash startup crash from the MSYS runtime race, git-for-windows/git#6368 — a crash status, an MSYS marker such as `add_item (` or `msys-2.0.dll`, and at most 4096 bytes of output, all three; a nested shell can look the same after the command has already had side effects, so this is not proof the command never ran) · `shell-start-hung` (Windows: no output and nothing but the shell in the job for 20s, so the task was killed. Usually the same race's hang, but a silent builtin-only command has no child process either and is killed the same way).

`work_kind` (a task's, in `--json` and `show`) is a guess from the command text: `test-suite`, `test`, `build`, `lint/type`, `git`, `read/search` or `other`; monitors are `monitor`. Agents write compound commands, so the heaviest simple command wins (test-suite > test > build > lint/type > other > git > read/search): `cd x && pdm run test > log 2>&1; tail -n 100 log` is a `test-suite`, not a read. `sh/bash -c '…'` is looked into, heredoc bodies are not, and wrappers (`pdm run`, `uv run`, `npx`, `xargs`, `env`, `timeout`, `python -m`) are peeled. A test runner with no target is a whole suite; a path, a node id, `-k`/`-m`/`--lf`, a `$` expansion, or targets fed by `xargs` make it `test`. It is computed when read, never stored, so a better rule also applies to old records. Runner options and their values (`npm --prefix web test`) are skipped, and selection flags count in any spelling (`-kauth`, `--test=name`). `npm test -- --run` remains a whole-suite run because `--run` selects one-shot mode, not tests. `pdm run py-compile`-style scripts count as `build` and `awk` as `read/search`, by choice. Project-specific script names that say nothing (`pdm run go`) land in `other`. Per-project command overrides are **not supported**.

### `show`

Everything about one id, any kind:

- **task / monitor:** status, exit, reason, session (state, pi pid), full command, cwd, pid, start/end/duration, when it was moved to the background, who spawned it (`origin`: `bash-fg`, `bash-bg`, `child-bash` with child and run, `monitor`), output and stderr paths, wake notification emitted → delivered (from the extension's events), its `work_kind`, CPU (user/sys, average cores, peak RSS, or why it was not measured), and the last 10 output lines.
- **agent (`ch_…`):** name/agent/model, run, status and end reason, error, start/end/duration, tool-call count, shells it spawned (tasks whose `origin.child_id` is this agent), cumulative provider `usage.input`/`usage.output` tokens and separate cache-read/cache-write counters, observed wall split, transcript path, the task prompt, and the last 20 lines of its result. Cached tokens are not folded into input. The split attributes assistant message-in-flight intervals to LLM, `tool_execution_start`..`tool_execution_end` intervals to tools, and admission wait to queue; unmatched or residual time is `unclassified` and sets `wall_approximate`. `output tok/s` = output tokens / LLM milliseconds × 1000; it is cumulative over observed LLM intervals, not wall time.
- **run (`run_…`):** its children as an `ls` table.

`--json` prints the underlying records, the output tail, and the related events.

### `top`

On a terminal, an interactive dashboard of connected sessions, agents, tasks, live CPU, and tokens. `--once` or a pipe prints the same plain-text snapshot as before; `--json` prints `TopReport` and exits.

```text
$ pi-famulus top --once
pi-famulus top — CPU totals are per-agent task CPU, including monitors; NOW is the latest sampled CPU rate (100% = one core).
AGENTS
  worker (ch_1234) | CPU 12s total, 85.0% now (sample 14:04:23) | 2 task(s) | tokens 8200 in / 460 out (cache read 6100 / write 280), 24.0 output tok/s | wall LLM 19s / tool 3s / queue 500ms / unclassified 20ms
WORK KINDS
  test-suite | 1 task(s) | CPU 10s total, 85.0% now (sample 14:04:23)
```

```bash
pi-famulus top [--once] [--interval 1s] [--session PREFIX] [--cwd DIR] [--json]
```

**Views and scope.** The default view is scoped to **active work only**: running agents and tasks, plus the ancestors needed to reach them. Finished rows stay hidden; `a` cycles Active → Connected (connected sessions, including idle ones) → All Retained.

- Session rows lead with the working-directory name. Session-owned monitors hang directly under the session (the synthetic `main` bucket is omitted in Active); subagent work shows `Session → Run → Agent → Task`. Live branches expand to the running leaf.
- Other views: `2` agents leaderboard, `3` flat task table, `4` merged events, `5` network (mesh identity, relay, and one row for each peer device with `kx` TLS key-exchange group and `rtt` latency color-coded green `<50ms`, amber `50–199ms`, red `>=200ms`; the tab's badge and the `PEERS` header both count connected devices, and `Enter` lists every address recorded for a device).
- In `5` network, REMOTE AGENTS lists the sessions on the other machines by machine label (case ignored), each row leading with its machine, and its header counts them per machine label. When they do not all fit, the header reads `REMOTE AGENTS (1–5 of 54)` and `PgUp` / `PgDn`, `g` / `G` (`Home` / `End`), or the wheel scroll the list; `↑` / `↓` still select a peer.
- Work-kind slot and CPU pressure stay in the header and, in Active scope, count only running work.
- The header shows mesh messaging state, connected-peer count, and device name: `active`, `local-only`, or `inactive`. Deliberately disabled messaging shows `msg inactive`; a bridge startup failure shows `msg unavailable`. Check `/famulus` or `pi-famulus status --json` for the reason for a bridge or mesh failure.
- Monitors show their stored `description`, or a short guess from the command (incident folder, ssh host and what it tails). Subagent rows show token I/O on the node and in the TOK I/O column.

**Keys and mouse.** `?` lists every key by screen.

- `s` cycles the sort: CPU / NOW% / MEM / WALL / TASKS / TOKENS / TIME. `/` filters by id, name, command, cwd, kind, or status.
- `MEM` is a running task's current resident memory (summed over its process group, sampled with live CPU) and, dimmed, a finished task's peak RSS of its largest process; tree rows sum the running tasks below them, and the header shows the total for all running tasks.
- `v` toggles a bottom preview; `Enter` opens a full-screen detail. Detail titles are `<id> · <label>`.
- `x` stops a selected running `sh_`/`mon_` task (`stopped:tui`) after confirmation, and never starts the daemon to do it.
- `+`/`-` steps the refresh interval across 500ms, 1s, 2s, 5s (default `--interval 1s`). `p` or `Space` pauses and resumes refreshing.
- `q` quits; `Ctrl+C` quits from anywhere. Status messages clear on the next key.
- Mouse: click a row to select it (click again to fold or open, double-click for detail), click tabs, Scope, or Sort, and use the wheel to move.

**Task detail.** The info panel (status, kind, wall, CPU, memory, exit, command, cwd, pid, start, and the absolute path of the stream on screen) stays pinned on top, and `output` and `stderr` are tabs (`1`/`2` or click). The command is clipped to one line; `e` expands it to every line, wrapped, with both the stdout and stderr absolute paths in full when they fit (`e` again collapses). When space is limited, paths show their tails with an ellipsis, prioritizing the selected stream on tiny panels; capped commands retain a `c` copy hint. `c` copies the full command and `p` copies the absolute path of the stream on screen: through `pbcopy` / `wl-copy` / `xclip` / `xsel` locally, otherwise (and always over SSH) through the terminal's OSC 52 clipboard. Copying runs without pausing the UI; each native helper has a 2 s write/exit deadline before trying the next route. OSC 52 requests are unconfirmed because terminals can ignore them; tmux uses `set-clipboard on` and does not require `allow-passthrough`. Blank lines are hidden; `b` shows them.

- `/` searches as you type: matches are highlighted and `n`/`N` step through them, or `&` (Tab while typing) shows only matching lines.
- Search is case-insensitive unless the query has an uppercase letter; `a|b` matches either.
- `Esc` clears the search, then closes.

**Agent conversation.** For an agent, the detail is the transcript as a thread (the newest 2 MiB when it is larger), not a 64 KiB tail or a clipped one-liner dump.

- Messages from the parent sit on an accent rail under a `┃ main → <agent>` header; each stretch of the child's own output opens with `● <agent>`.
- Assistant prose is plain text with light markdown (headings, bullets, quotes, fenced and `inline` code, **bold**). Text the agent writes beside a tool call stays visible; only real reasoning folds as `∴ Thinking`.
- Each tool call or thinking block is one line (`▸ ✓ bash  rg loader`, `▸ ∴ Thinking`) that unfolds in place under a thin rule; click its chevron, or press `o` to unfold all. Consecutive tool and thinking rows stack without gaps.
- Follow-tail is the default: scroll up to read history, scroll to the end to stick again. `f` turns following off or on, and `g`/`G` jump to the top or the end. A scroll thumb shows progress and the title shows `● following` or the scroll position.
- A status line shows a `working` spinner while the child is live, plus tokens / tok/s / llm / tool / queue / shells.

**Look.** The screen is laid out like btop: rounded boxes with colored borders, titles and hotkey digits cut into the border (`¹pi-famulus`, `²work kinds`, `¹tree ²agents ³tasks ⁴events`), key hints and the `n/total` position in the main box's bottom border, green→yellow→red gradient meters, and braille history graphs of CPU and running tasks.

- The header shows `● live 1s · HH:MM:SS`, the time of the last snapshot, so every refresh is visible. Running tasks and agents spin while they run; redraws stop when nothing visible runs or the view is paused.
- Columns that are blank on every visible row are hidden, and the selected row is marked `▌` and highlighted.
- Key hints drop the least important first on narrow terminals, so `? help`, `q quit` (or `esc close` in a detail), and the position always show.
- Status glyphs match the pi extension: running ● green, pending ○, completed ✓, failed ✗ red, stopped / timeout ■ amber.

`--session` and `--cwd` restrict every form of `top` (the TUI, `--once`, `--json`, and piped output) the same way they do `ls`. Layout clips every row to the terminal width (no wrapping): compact under 100 columns, standard 100–139, wide at 140+. Short terminals (`rows < 20`) use a two-line header and disable the preview split.

`CPU total` combines final runner CPU from ended tasks (including monitors) with daemon live process-group estimates for running tasks; shell tasks attributed to a child use `origin.child_id`, while monitor tasks without a child id appear under `main <session>`. It is not a measurement of remote model compute or agent runtime overhead. `NOW` is the recent sampling interval, which refreshes about every 2s; percentages can exceed 100% when multiple cores are used. A `NOW` value of `unavailable` (JSON `cpu_now_stale: true`) distinguishes a failed sample from no sample yet; `sample` is the most recent successful timestamp (`cpu_sampled_at` in JSON). Agents with usage but no shell tasks still appear. `tokens_input` is exactly provider `usage.input`; cache-read (`tokens_cache_read`) and cache-write (`tokens_cache_write`) counts are separate and not included in input. Header token totals skip agents that omit a field, so one legacy record does not blank the sum. `output tok/s` is cumulative provider output tokens divided by observed assistant-message LLM milliseconds × 1000, not total elapsed time; it is unavailable when either value is missing. Wall split classifies observed LLM message, tool execution, and admission queue intervals; unclassified time is approximate and is not assigned to a phase. `--json` returns `agents[]` and `work_kinds[]` with millisecond totals, separate cache counters, and optional CPU rates plus freshness fields. Never starts the daemon.

### `stats`

Where retained task wall time and CPU went, grouped by the subagent that ran each task, by the task's work kind, or both:

```text
$ pi-famulus stats --by agent,kind
AGENT                     KIND        TASKS   WALL     CPU  CORES  UNMEASURED  KILLED  KILLED-WALL
wave2-kms (ch_1f1f7f0e)   test-suite      4  1h06m  3h41m    3.3           1       1       20m14s
wave2-kms (ch_1f1f7f0e)   lint/type       3  6m10s  4m02s    0.7           0       0          0ms
main 01a10bda             git            39  1m02s   3.1s    0.1           0       0          0ms
TOTAL                                    46  1h13m  3h45m    3.0           1       1       20m14s
```

- **AGENT** is the subagent in the task's `origin.child_id`, named from its agent record (`name (ch_…)`; the bare id when the record is gone). Tasks a session's main agent ran itself (including monitors without a child id) are `main <session>`.
- **KIND** is the task's `work_kind` (see `ls`): `test-suite`, `test`, `build`, `lint/type`, `git`, `read/search`, `other`, or `monitor`. Not the shell/monitor `KIND` of `ls`. `npm test -- --run` is still a whole suite (`--run` selects one-shot mode, not tests); a path or test-name filter makes it `test`.
- **WALL** sums the tasks' durations (a running task's so far). **CPU** sums user + system CPU for tasks with a final measurement or a live process-group estimate, and **CORES** divides it by the wall time of those same tasks. **UNMEASURED** counts tasks without an available final/live measurement (e.g. SIGKILLed with their runner by `--timeout-ms` or after a stop's grace, or recorded by an older manager); `-` means no task in the row was measured. Live CPU is best-effort and sampled about every 2s; see `ls` for what CPU covers.
- **KILLED** / **KILLED-WALL**: tasks that ended `killed` and the wall time they ran before that.

Every retained task record counts, including finished work of gone sessions (`ls` leaves those out); rows are sorted by CPU, then wall time, with a `TOTAL` row last. Filters as in `ls`: `--session PREFIX`, `--cwd DIR`, `--since DUR` (tasks running at some point within it). Per-project command overrides are **not supported**; commands use the built-in classifier, so opaque scripts can land in `other`. `npm test -- --run` is classified as a whole suite (`--run` chooses one-shot mode, not test selection). `--json` prints the groups with raw milliseconds (`wall_ms`, `cpu_user_ms`, `cpu_sys_ms`, `cpu_ms`, `measured`, `measured_wall_ms`, optional `cpu_now_percent`, `cpu_now_stale`, `cpu_sampled_at`, `killed`, `killed_wall_ms`, and `avg_cores` when measured wall time is nonzero). Never starts the daemon.

### `agent`

```bash
pi-famulus agent ch_7d0e22a1          # conversation, preamble hidden
pi-famulus agent ch_7d0e22a1 --full   # include system prompt / agent preamble
pi-famulus agent ch_7d0e22a1 -f       # keep following
```

Renders the transcript `sessions/<sid>/agents/<ch>.jsonl` (one JSON object per message: `role`, `text`, `tool`, `args`, `isError`, `ts`). Without `--full`, `system` messages and lines marked `"preamble":true` are hidden, and the first user message is shown as the task prompt (`prompt_head` from the agent record).

### `events`

```text
2026-09-23 14:03:22.123 0199aaaa manager   task.exit          sh_3f2a91c0 cpu_sys_ms=9214 cpu_user_ms=201330 duration_ms=64012 end_reason=exited exit_code=0 max_rss_kb=412880
2026-09-23 14:03:22.140 0199aaaa extension wake.emit          - kind=task ids=["sh_3f2a91c0"] batch=1
2026-09-23 14:03:22.140 0199aaaa extension wake.deliver       - kind=task mode=steer
2026-09-23 14:03:31.502 0199aaaa extension wake.inject        - kind=task ids=["sh_3f2a91c0"] as_of=1790143402140 lag_ms=9362
```

`wake.deliver` is when the extension handed the wake to pi; `wake.inject` is when it entered the model's context, and `lag_ms` how long it waited in between (a steered wake waits for the parent's current tool calls and turn). Passive wakes (`mode=passive`) have no `wake.inject`: pi appends them when they are sent.

The event log, merged and time-ordered across every session (plus daemon events). Filters: `--session PREFIX`, `--id ID` (matches `id`, `child_id`, or an entry of `ids`), `--since DUR`. `--json` prints one raw event per line with a `session` field added. `-f` follows all files, including sessions that appear later. Malformed lines are skipped, with a count on stderr.

What is logged: see design §3.3 "Event log". The manager writes `session.connect/disconnect`, `session.gc`, `task.start/background/stop/exit`, `daemon.start/shutdown/upgrade`, `capacity.changed`; the extension writes wake, monitor, agent and decision events.

### `log` / `tail`

```bash
pi-famulus log                    # last 100 lines of manager.log, local timestamps
pi-famulus log -f
pi-famulus log sh_a1b2c3d4        # task's merged stdout+stderr
pi-famulus log -f sh_a1b2c3d4 --stderr
pi-famulus log ch_7d0e22a1        # agent: rendered transcript
pi-famulus tail sh_a1b2c3d4       # = log -f; -f is accepted and ignored
```

| Flag | Meaning |
|---|---|
| `-f` / `--follow` | Keep reading new bytes (`tail` always follows) |
| `-n` / `--lines` | Trailing lines before follow (default 100) |
| `--stderr` | `<task>.stderr` instead of the merged `.output` (tasks only) |

`log`/`tail` read files directly (polling ~200ms); `output` goes through the protocol:

| | `log` / `tail` | `output` |
|---|---|---|
| Source | On-disk `.output` / `.stderr`, agent transcript | Protocol cursor (ring + file), agent result |
| Best for | Watching by hand | Scripts matching extension semantics |
| Starts the daemon | No | Yes |

### `doctor`

Health checks, one line each (`ok`, `fixed`, `warn`, `FAIL`), then `ok` or `N problem(s) found`. **Exit status 1 when any check fails.**

- home exists (doctor never creates it)
- socket path length fits a unix socket (103 bytes on macOS, 107 on Linux); on Windows, the named pipe name is shown instead
- `config.json` parses; the manager path from `PI_FAMULUS_MANAGER_PATH` or `managerPath` exists
- daemon: running exactly when it holds `manager.lock` (the recorded pid is not trusted; it may belong to another process after a crash). Running → probe the socket. Not running → take the lock and remove stale socket/pid files (`fixed`, not a failure)
- protocol: every connected session announced the manager's protocol
- stale agent records: an agent says running but its session is gone
- orphan pids: a task still running with no manager to own it
- session retention: `goneSessionRetention` and `emptySessionRetention` in `config.json` are valid durations
- task retention: `finishedTaskRetention` in `config.json` is a valid duration
- agent retention: `parkedAgentRetention` and `finishedAgentRetention` in `config.json` are valid durations
- subagent session retention: `subagentSessionRetention` in `config.json` is a valid duration
- sessions dir size (warn above 100 MiB)

---

## Acting on tasks

### `output`

```bash
pi-famulus output sh_a1b2c3d4
pi-famulus output sh_a1b2c3d4 -f              # follow until finished and caught up
pi-famulus output sh_a1b2c3d4 --max-bytes 4096
```

The same byte stream the extension sees (§3.3 cursor reads; chunks never split a UTF-8 character). `--max-bytes N` prints **at most N bytes in total**; a character that would cross the limit is left out. For an agent id, prints the agent's result.

### `wait`

```bash
pi-famulus wait sh_a1b2c3d4 --budget-ms 5000
```

| Outcome | Printed line |
|---|---|
| Exited | `done exit_code=N` / `done exit_code=null` |
| Budget expired | `not done (budget expired; task still running)` |
| Agent finished | `done status=completed` |

Exit status 0 in every case unless the request fails. The task keeps running after the budget expires.

### `stop`

Stop one task: SIGTERM to its process group → 2s → SIGKILL (§3.3), recorded as `stopped:cli`. Prints `stopped <id>`, or `<id> already finished (<reason>)` for a task that had already ended (leftover background children of a finished task are still cleaned up). For an agent id: `agents run inside pi; stop from /tasks or ask the agent` (exit 1): the CLI cannot reach in-process children.

### `kill-session`

Stops every running task of a session (list + stop, reason `cli`).

### `start`

Convenience spawn for scripting and smoke tests. Binds the task to an extension-style session (default `cli`).

```bash
pi-famulus start 'echo hello'
pi-famulus start --session my-sess --cwd /tmp --timeout-ms 60000 'sleep 5 && echo done'
pi-famulus start --kind monitor --background 'while true; do date; sleep 1; done'
```

| Flag | Default | Notes |
|---|---|---|
| `--session` | `cli` | Owning session id |
| `--kind` | `shell` | `shell` or `monitor` |
| `--cwd` | process cwd | Working directory |
| `--timeout-ms` | none | Hard kill ceiling (`end_reason: timeout`) |
| `--background` | off | Semantic marker only |
| `<COMMAND>` | required | Run via `sh -c` (Windows: pi's bash when available, else `cmd.exe /d /s /c`; see design §3 rulings) |

Prints `task_id=sh_… pid=12345`.

---

## External relay

`pi-famulus relay serve` starts a standalone Rust relay immediately with zero configuration (defaulting to `<home>/relay`, `0.0.0.0:7443`, auto-generated Ed25519 TLS key, SQLite store, and auto-enrolled local mesh root when present). Pass `--config /path/to/relay.json` to supply explicit policy/limits. `--transport rpk|proxy|dual` selects the listener; `proxy`/`dual` bind HTTP/WS on `--http-bind` (loopback by default, e.g. behind `cloudflared tunnel --url http://127.0.0.1:7444`) and expose `/relay/v2/{open,rpc,stream,poll,ack}`. Add `--ohttp-gateway` (forbidden with `transport = rpk`) to also serve `GET /.well-known/ohttp-gateway` and `POST /ohttp` (1 MiB RFC 9458 / 5 MiB Chunked OHTTP, 16 KiB max sealed chunk). Clients configure OHTTP with `pi-famulus mesh relay set https://<origin>/relay/v2 --pin <hex> --transport ohttp --ohttp-relay https://<relay>/ [--ohttp-gateway https://<gw>/.well-known/ohttp-gateway] [--ohttp-streaming auto|chunked|poll]`; `mesh invite` embeds relay OHTTP hints automatically. Use `pi-famulus relay init`, `pi-famulus relay root ls|add|rm`, and `pi-famulus relay info` to inspect or manage roots (and `ohttp_keys_present`). See [Standalone relay and hosted policy](relay-policy.md).

## Daemon

### `config`

Set or read runtime settings. `max-load` is the machine-wide concurrent subagent budget (default 8). Protocol 5 also supports per-kind keys `max-test-suite`, `max-test`, `max-build`, `max-lint/type`, `max-other`, `max-git`, and `max-read/search`; unset kinds inherit the current global limit except test/test-suite, which default to 2. Changes persist in `config.json`, take effect without restarting the daemon, and re-evaluate queued admissions. See [Machine-wide agent capacity](global-capacity.md) for the field map and scheduling behavior.

```bash
pi-famulus config get max-load
pi-famulus config set max-load 12
pi-famulus config set max-test-suite 3
pi-famulus config get max-test-suite
```

### `daemon`

Runs the manager in the foreground (what auto-spawn uses); `--foreground` also logs to stderr. One daemon per home: the daemon holds `manager.lock` for its lifetime; a second one prints "already running" and exits 0.

### `upgrade`

Replaces the running daemon, in place, with the binary now installed at its path: same pid, every task keeps running (and later reports its real exit code), clients reconnect by themselves within tens of milliseconds. Requests in flight during the switch are resent by the clients; a `start` is never run twice.

```text
upgraded in place: 0.1.0 -> 0.1.1 (pid 4321, generation 1, 3 running task(s) kept)
```

- The daemon execs the file at **its own path** (`binary:` in `status`), not the CLI you run. Running `upgrade` from another file (say a fresh `target/release`) prints a note saying so; install the build to that path first.
- The new binary is checked first (`__handover-check`). A missing, broken or incompatible binary stops the upgrade before anything is touched: `upgrade not done, still running 0.1.0: …` (exit 1).
- If the switch itself cannot finish (quiesce over 5s, exec failure), the daemon keeps running the old binary and says why.
- An upgrade and a shutdown exclude each other. A daemon that is shutting down is not upgraded, and a shutdown decided while an upgrade is under way (`shutdown`, SIGTERM, SIGINT) abandons the upgrade.
- From the moment the upgrade closes connections until 30s after the switch, nothing is removed or moved and the daemon does not shut down for lack of clients, so that pi sessions can reconnect and say what they have open. The same holds for 30s after an upgrade that failed once connections were closed.
<!-- deferred: a signal that arrives after the last check before the exec | impact: that one SIGTERM or SIGINT is ignored and the new image keeps running | trigger: a report of a stop ignored during an upgrade -->
- If the new binary cannot restore, it exits and every task is cleaned up, as in a crash (no crash recovery); `upgrade` reports `the manager (pid N) exited during the upgrade`.
- With no daemon running: `pi-famulus is not running; the next client starts the installed binary` (exit 0).
- The daemon does the same by itself when the file at its path changes and settles (checked every 2s). `status` then shows `upgrades: 2 (last: 0.1.0 -> 0.1.1, binary-changed, 3m ago)`, or `upgrades: 1 (last attempt failed 2m ago, cli: …)`; nothing while there has been no upgrade. `status --json` has `generation` and `last_upgrade` (`trigger: "cli"` or `"binary-changed"`).

### `shutdown`

Asks the daemon to shut down gracefully: every running task and every leftover process group of a finished task gets SIGTERM, then SIGKILL after 2s; records end as `manager-shutdown`. Prints `manager shutting down` on stdout; with no daemon, prints `pi-famulus is not running` on stdout and exits 0. The daemon also shuts itself down ~5s after its last client disconnects, once no hosted child is at work (warm, or parked with its process still starting or in a turn).
<!-- deferred: log lines still written under the state lock on error paths (a tee that does not start, a hung shell start, a record that cannot be persisted, a claim that cannot be saved at a hello) | impact: a log write that stalls stalls every request | trigger: a report of a daemon hanging with a slow or full disk -->

The manager is the parent of every task and there is no crash recovery. Each task runs under a small runner (`pi-famulus __run`) that holds a lifeline to the daemon. If the daemon dies without shutting down (`kill -9`, a panic), every runner sees the lifeline break and takes its process group down: SIGTERM, then SIGKILL after 2s, background children included. The next daemon re-adopts nothing and signals nothing: only records still persisted as `running` are marked `orphaned` with `end_reason: manager-crash`; a command that already exited (even if its guardian runner is still cleaning up leftover children) has a terminal record that stays unchanged.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success, including `wait` budget expiry, `stop` on a finished task, `shutdown` with no daemon, and a reader closing the pipe |
| `1` | Error (`pi-famulus: …` on stderr), `status` with no daemon, a `doctor` check failed. A missing session, a missing bridge socket and an unavailable Herdr are errors of this kind |
| `2` | Invalid command line: an unknown command or flag, or a missing argument (the parser's `error: …` on stderr) |

## Retention and caps

Old state is removed automatically: by the daemon, except for finished agent records, which the extension that owns the session trims. Retentions are durations (`30m`, `24h`, `7d`, `0s` = at the next pass) set in `<home>/config.json`. The daemon reads them when it starts; the extension reads `finishedAgentRetention` at each trim. An invalid value makes `pi-famulus doctor` fail, and that key's default applies. Caps are fixed and drop the oldest first.

"Tick" below is the daemon's cleanup pass: every 60 seconds, or more often when a session or task retention is shorter (at least one second apart). The first tick comes one interval after the daemon starts, or after 10 seconds if that is sooner. "At the transition" means at the moment the item changes state, without waiting for a tick. "Trim" is the extension's pass over its own session's agent records: when it first connects, then every 5 minutes.

| What | Retention (key, default) | Cap | Age is measured from | Enforced |
|---|---|---|---|---|
| Gone session with nothing under `tasks/` or `agents/` | `emptySessionRetention`, `5m` (never longer than `goneSessionRetention`) | 256 (sessions whose `owner.json` names a live process are not counted) | last write in the directory | tick |
| Gone session with tasks or agent records | `goneSessionRetention`, `24h` | 2,000 (sessions that owe a completion wake, or whose `owner.json` names a live process, are not counted) | last write in the directory | tick |
| Disconnected sessions held in daemon memory | none | 512 (sessions with live work are not counted) | last seen | on disconnect and tick |
| Parked hosted agent (`agents/<id>.json` and its prompt) | `parkedAgentRetention`, `24h` | 64 per parent session (a claimed record counts under the parent it returns to), then 256 overall, over every record on disk | when it went idle | cap when a child parks or exits, and on tick; retention on tick |
| Finished agent record and transcript (`sessions/<sid>/agents/`) | `finishedAgentRetention`, `24h` | 200 removable records per session | when it ended | trim |
| Finished task record and output | `finishedTaskRetention`, `24h` | 500 per session, 2,000 overall | when it ended | tick |
| Subagent session archive (`agents/sessions/`) | `subagentSessionRetention`, `60d` | none | file modification time | tick, and before an idle exit |
| A session's `events.jsonl` | rotated at `logMaxBytes` | current file and one older one | size | when the daemon writes a line |

<!-- deferred: a count or byte cap on the subagent session archive | impact: agents/sessions/ grows with use for up to 60 days | trigger: the /famulus Storage page shows growth that matters (owner decision 2026-12-28: observe first) -->
<!-- deferred: enforce the finished-task caps when a task ends | impact: a burst can exceed 500 per session or 2,000 overall until the next tick | trigger: a burst large enough to hurt disk or memory within one tick -->
<!-- deferred: tie the empty-session, parked-agent and finished-agent retentions to goneSessionRetention | impact: someone who lengthens goneSessionRetention still loses parked records after 24h and empty sessions after 5m unless those keys are set too, and resuming a session trims its agent records older than 24h | trigger: a report of records gone earlier than the configured session retention -->
<!-- deferred: remove a session directory within 2 seconds of its last agent record write | impact: at a `0s` retention, and in the sweep before an idle exit, such a directory stays until a later sweep | trigger: a report of session directories left behind by short runs -->

No cleanup pass starts, and nothing is removed or moved, from the moment an [upgrade](#upgrade) closes connections until the end of the grace period after it, or for 30s after an upgrade that failed once they were closed; no pass starts once a shutdown is decided. This covers sessions, finished tasks, parked agent records (also the cap applied when a child parks), the session archive, the migration and the dropping of claims.

What each rule spares:

- **Sessions.** A session is never removed as a whole while it is connected, owns a running task or a live process group, owns a warm hosted child or a parked one whose process is still working, or its `owner.json` names a process that is still alive. A gone session that holds a finished agent record with an undelivered completion wake (`wake_due`) is kept too, with no time limit, and does not count toward the 2,000. A session whose `owner.json` names a live process is not a candidate at all, so it counts toward neither session cap. Neither is one whose `agents/` was written within 2 seconds of the current time; a modification time further ahead than that, as after the clock was set back, counts as old. A session is chosen for removal, by age or by a cap, only after its records have been read in that same sweep. When the removal is committed, the owner is checked again and no agent record is read: a directory whose `agents/` changed since the scan waits for a later sweep. A session dropped from daemon memory (the 512 cap) may have connected since the scan, so while the latest activity of any dropped session is later than the scan's start, sessions not in memory are spared for that sweep. A session directory that cannot be looked at (an I/O error other than "not found") is kept, counts toward neither cap, and `manager.log` gets one line about such directories per sweep. A removed directory is renamed into `<home>/trash/` under a `held-` name and looked at once more: if an owner has appeared or its records have changed, it is put back, else it is deleted from there. One that cannot be put back, because its path has been made anew with something in it, stays in the trash, is never emptied, and `manager.log` gets one line naming it. A daemon that is about to shut down for lack of clients and has not completed a session pass runs one first: it removes at most 256 sessions, moves at most 64 [older session files](#migration-of-older-child-sessions) (examining at most four times as many) and examines at most 256 expired files of the session archive, claimed files and those of a child in memory not counted. It removes and moves no session directory or file before the first tick is due: an exit that comes sooner and has something to do waits for it, and only one such sweep runs at a time.
- **Connected sessions are still trimmed inside.** The daemon removes finished tasks in every session, connected or not. A finished task whose process group still has members is kept until it empties.
- **Agent records.** The daemon never deletes one on its own; it leaves with its session directory. The trim touches only the session its pi owns, and only while that pi is connected and its `hello` acknowledged, and another process has not taken the session over. It keeps running and pending records, records with `wake_due`, warm children, and children of runs still in the extension's registry (a run whose result the parent has not received stays there). Of the rest, a record is a candidate when this process wrote it (`writer_pid`), when the process that wrote it is gone, or, without a writer stamp, once it ended more than 24 hours ago; in each case its run must have no unfinished record. The daemon decides about every candidate: each trim pass that has something due asks once for the status reply's `warm_agents` and keeps the children listed there (warm, or parked with a process still working). If that call fails or the reply has no `warm_agents` (an older daemon), the pass removes nothing. The 200 cap counts only the records that passed these checks. A session that no pi has open, or one served by an older extension, is not trimmed.
- **Parked agents.** Warm, starting and running children are kept, and so is a child a user has attached to or opened in an interactive pi (until the last such pi disconnects). Looking at a child (`top`, `attach`) attaches nobody and leaves its idle clock running; a user is attached once pi accepts a prompt they typed. A record on disk that no loaded child owns is checked again when it is deleted: it stays if the child is now in memory, or if the record or its prompt changed since the scan. Such a record is moved into `<home>/trash/` first, and its prompt with it; the record and prompt of a child the daemon drops from memory are deleted directly. A prompt written in the last 10 minutes is never removed, with its record or without, since a spawn under way may be about to read it; it is collected later as an orphan. A record that cannot be read is kept, counts toward neither cap, and `manager.log` gets one line per sweep saying how many were kept.
- **Archive.** Only regular files directly in `agents/sessions/` are removed, looked at again at the removal: links and directories there are left, and nothing below them is swept. Swept on each tick and, by a daemon that shuts down for lack of clients before it has completed a session pass, on the way out; not at daemon start. An expired file is moved into `<home>/trash/` and deleted from there. When a deletion is committed, the daemon keeps a file that a user has [claimed](#subagent-session-files), that a connected pi session reports open, that a record it holds in memory names, that a child is starting on (until its process has named its own file or the start has failed), that belongs to a child it holds in memory, or that was just written. It deletes no session file while it cannot read or write the claimed set.

<!-- deferred: telling a clock set back from a file system whose clock runs ahead | impact: with `<home>` on one more than 2s ahead, two writes within one of its coarse file times can go unseen, and a session that owes a wake be removed | trigger: a report of a lost completion wake with `<home>` on a network file system -->
<!-- deferred: return or delete a `held-` directory in the trash | impact: one that could not be put back, or whose daemon died between the rename and the last look, stays on disk, and what it held (records, a wake owed) is not seen by its pi until moved back by hand | trigger: a report of such a directory, or of the log line naming one -->
<!-- deferred: hold the startup task and record sweeps, and the trims at a park, until the reconnect grace has passed | impact: seconds after a restart, finished tasks and parked records past their retention or cap go although their pi has not reconnected | trigger: a report of a task or a parked child gone right after a crash restart -->
<!-- deferred: tell an unreadable record from none where records are loaded, and where the migration looks for directories | impact: a child whose record cannot be read at start is not listed, and nothing keeps its session file from the archive sweep once past `subagentSessionRetention` | trigger: a report of a child or its conversation gone after a permission or I/O error under `agents/` -->
<!-- deferred: leaving alone a `trash/` that is itself a link to a directory | impact: a user who links `trash/` to a directory with other files loses them | trigger: a report of files gone from a linked trash -->
<!-- deferred: leaving alone an `agents/prompts/` that is itself a link to a directory | impact: a user who links it to a directory with other `.md` files loses the old ones | trigger: a report of files gone from a linked prompts directory -->
<!-- deferred: clear stale wake_due flags on records of sessions that are never reopened (whether an undelivered wake should expire is an open policy question) | impact: those session directories are kept indefinitely | trigger: flagged sessions dominating sessions/ on the Storage page -->
<!-- deferred: release a run whose completion wake exhausted its retries from the extension's registry | impact: the run and its records are held for the life of the pi process | trigger: repeated WAKE_UNDELIVERED warnings in a long-lived session -->

A session is *gone* once its pi process disconnects. Gone sessions leave `ls` and `sessions` immediately; until their directory is removed, `show`, `agent` and `events` still reach them.

```json
{ "goneSessionRetention": "24h", "finishedTaskRetention": "24h", "subagentSessionRetention": "60d" }
```

## Subagent session files

Each hosted subagent has its own pi session file. New children keep it in `<home>/agents/sessions/` (`<timestamp>_<child id>.jsonl`), not in pi's session directory, so it does not appear in `pi -r`. To open one:

```bash
pi --session ~/.pi/agent/pi-famulus/agents/sessions/*_ch_7d0e22a1.jsonl
```

pi does not lock session files. While a child is warm, use `pi-famulus attach <child-id>` instead. The files are removed 60 days after their last write (`subagentSessionRetention`), except those [the archive rule](#retention-and-caps) keeps.

**Claimed files.** A pi that is not a hosted child claims a child's session file as soon as it connects with that file open. The file is recognised by its name (`<timestamp>_<child id>.jsonl`, in any directory) or by being in the archive, so neither a control record nor a directory the daemon knows is needed. A symlink counts as the file it leads to, also when that file is not there yet (up to 40 links in a chain): the path pi reports and its resolved form are both checked, and the resolved path is what is recorded. While a claimed or open path cannot be followed (a loop, a directory that cannot be searched), no session file is moved or deleted. The claim is saved in `<home>/claimed-sessions.json`: the daemon never moves or deletes a claimed file, and drops the entry only when the file is gone and no connected pi has it open, so a file that pi has not written yet stays claimed. No entry is dropped before the first [tick](#retention-and-caps) after a daemon starts, or during the grace period after an [upgrade](#upgrade), so that pi sessions can reconnect and say what they have open. A parked child opened this way belongs to that pi, and its parent cannot drive it. When several pi sessions open it, it belongs to the latest one still connected, and parking or taking it over does not hand it back while one of them is connected. When the last one disconnects the child goes back to its original parent and can be resumed and evicted again; the file stays claimed.

**Open files.** A child is not started (a launch with an explicit file, a resume, or a respawn by the daemon) while a connected pi that is not a hosted child has one of its session files open: the file on record, or one that `session_file` or `--session` names, in the request or as the daemon kept it from an earlier one, each also under its name in the archive. The start fails with an error naming that pi session, and is accepted again once the pi disconnects. This is checked before anything else, so a file that is open but not written yet is refused as open, not as missing. A claim alone does not block a start: it keeps the file from migration and retention.

<!-- deferred: stop a warm child, or refuse its input, when a user's pi opens its session file | impact: unless the user picks Take over in the TUI, the child keeps running and its parent can still send it input, so two processes can write one file | trigger: a report of a damaged child conversation, or a change to how hosted sessions are taken over -->
<!-- deferred: know which files are open before clients reconnect after an in-place upgrade | impact: a child start in that window is not refused, so two processes can write one file | trigger: a report of a child started on an open file right after an upgrade -->
<!-- deferred: check a spawn that passes only --session-id (an older extension) against open files when the daemon has no session file on record for the child | impact: such a spawn is not refused, so two processes can write one file | trigger: a report from a mixed-version install -->

**Resuming.** A new child is launched with `--session-dir` and `--session-id`; an existing one is reopened with `--session <file>`. The daemon takes the file from its control record for the same run, else from the `session_file` of the `agent_spawn` request (the extension sends it with every `--session`), else from pi's `--session`, at that path or under the same file name in the archive. A recorded file and a file the request names that hold two different conversations are refused, and both are named. It then starts pi on exactly that file, as the only session flag. pi's part of the command is taken from the first `--mode` on, so a wrapper in front of it, such as `/usr/bin/env -- pi`, is neither scanned nor rewritten; a request that names a file other than the recorded one is logged in `manager.log`. A zero-length file counts as missing, here and in the extension, since pi starts an empty conversation over it; a path that cannot be looked at, or is not a regular file, is refused, since it proves neither. The daemon never picks a file by child id, and refuses a spawn for an existing child under a different run id. Whether a child may be started without a conversation is for the request's `conversation` field to say (`required`, `fresh`, or absent from an older extension; [design §3.3](design.md#33-transport-and-protocol)). A child that never got a reply and whose recorded file is missing is launched anew, unless the request says `required` or itself names a file that holds nothing: the lost name is dropped, and a command left without `--session` and `--session-id` gets the first launch's `--session-dir` and `--session-id`, which the daemon also keeps for its own restarts. On the extension side, resuming a child that had a conversation and has no session file fails with `conversation is gone`, and the child is shown as not resumable. The extension records a conversation at the child's first assistant text or tool call (`had_turn`; the older `completed_turn` is still read), also from an assistant message the daemon truncated or a tool end whose start it did not see, and tries a failed record write again on a later event; the daemon records it at the first finished assistant message, which also covers one with neither. The daemon's `had_turn` is in every state it reports of a child (the `hosted_lookup`, `hello` and `agent_spawn` replies and `agent_state` events), and the extension writes it to the agent record from each of these as it arrives (a failed write is tried again; the lookup made when a user opens a child's own session is not recorded), so a turn the parent did not watch survives the control record's eviction. New child ids avoid ids already used in the archive, in pi's session directory for the working directory, or in the session's records.

<!-- deferred: find where pi's arguments start when a wrapper command itself takes `--mode` | impact: the wrapper's `--mode` is taken for pi's, so on a resume `--session` can be put among the wrapper's arguments and the start fails or opens another conversation | trigger: a report from an install whose pi command passes `--mode` to a wrapper -->
<!-- deferred: drop an older lost file named by a request when the record names a newer one that is not written yet | impact: the spawn of a child that never replied is refused | trigger: a report of such a child that cannot be started -->
<!-- deferred: persist `session_file` from a spawn across a daemon restart | impact: a respawn after a restart has only the control record's file and the stored command's `--session` to go by | trigger: a report of a child respawned on the wrong file, or blank, after a daemon restart -->
<!-- deferred: record the `had_turn` of the lookup made when a user opens a child's session | impact: the record belongs to the child's parent session; if that parent never heard of the reply and the daemon evicts the child, a resume may hand a child that had spoken its task again | trigger: such a report after a takeover -->
<!-- deferred: queue a child's first turn for a parent that is away when it happens | impact: the daemon reports `had_turn` then only in that moment's `agent_state` event and in later replies; a parent away until the control record is evicted never learns of a turn that was only a tool call and may start the child blank | trigger: a report of a child restarted with no history after its parent was away -->
<!-- deferred: protect children resumed by an extension older than the session archive | impact: if such an extension resumes a child whose file was migrated and whose control record was evicted, it starts it blank | trigger: a report of a resumed child with no history after a mixed-version upgrade -->

### Migration of older child sessions

Children created by earlier versions kept their session in pi's session directory. The daemon moves those files into `<home>/agents/sessions/`, a batch per tick, finding the directories from the agent records it has when it starts, before it accepts a connection; if no record names one (and no earlier, unfinished migration saved one in `session-migration.json`), nothing is moved.

It moves only files named like a child session (`<timestamp>_ch_<8 hex digits>.jsonl`). It leaves a file where it is when the child is warm, starting, running or attached; when the file is [claimed](#subagent-session-files); when the recorded path is not a regular file (a link is not moved in place of the file it leads to); when a child is starting on it; when a connected pi session has reported it as its own; when a connected pi session without `owner.json` (an older extension) has a record of that child; when it was written in the last hour; or when the archive already has a file for that child. A file that is only busy for now, and a move that fails, is tried again on a later tick; `manager.log` records failures. A directory that exists but cannot be read is logged once and keeps the migration and its saved directories for a later tick. Across devices the file is copied and the original then removed. It never overwrites a file, and moves nothing while the claimed set cannot be read or written. A child whose file stayed behind keeps using it: when the extension has to re-create the child, it finds the file in pi's session directory and passes it with `--session`.

The 60-day rule then applies to moved files by their modification time, so **files already older than 60 days are removed by the next tick**, unless [something still uses them](#retention-and-caps). To keep more, set `subagentSessionRetention` before upgrading. `manager.log` has a `session migration:` line with the counts.

<!-- deferred: files that are never moved for another reason than a claim count at every pass | impact: with more of them than one pass examines, the files after them stay where they are | trigger: a report of session files never migrated -->
<!-- deferred: tell an unreadable or corrupt session-migration.json from an empty one | impact: directories only that file named are forgotten, so their child session files stay in pi's session directory | trigger: a report of child sessions left behind with no record naming their directory -->

### A parked child the daemon dropped

Parked control records are dropped after their retention or beyond the caps, without a notice. The extension still holding the child re-creates it under the same id on the next input, with the conversation from its session file. A child that never answered has no file: a steer, follow-up or stall retry alone does not start it, the turn fails, and `resume` starts it on its task followed by the message. If the file of a child that had a turn is gone, or the re-creation fails for another reason, the turn fails with the reason and `subagent list` shows the child as not resumable.

The extension keeps in memory the last 64 finished runs whose result the parent has received, and every run whose result is still to be delivered. A run's children are those held in memory together with those in the session's records, so `subagent` `get` and `status` list all of them without starting a process, `interrupt` and `extend` see a run that exists only on disk without starting anything, and `resume` or `steer` bring the chosen child back, whether it is named by `child_id` or `run_id`. A `child_id` shaped like a child id (`ch_` and 8 hex digits) is matched by id only and never falls back to a name, so a child given such a name cannot be addressed by it. Lookups by id or name stay inside the current session (inside the run when `run_id` is given), and a name shared by several children there, counting those only in the records, is an error that lists their ids. See [the tool reference](tools.md#subagent). Once the record is removed (finished-agent rule above), the child is unknown.

## Typical workflows

```bash
# What is running, where, and why did the last thing stop?
pi-famulus ls
pi-famulus ls --since 10m
pi-famulus show e1351cb1

# What did a subagent do?
pi-famulus ls | grep agent
pi-famulus show ch_7d0e22a1
pi-famulus agent ch_7d0e22a1

# Why didn't a notification arrive?
pi-famulus events --id sh_3f2a91c0

# Smoke-start and watch
line=$(pi-famulus start 'for i in 1 2 3; do echo $i; sleep 1; done')
id=${line#task_id=}; id=${id%% *}
pi-famulus tail "$id"

# Health
pi-famulus doctor
```
