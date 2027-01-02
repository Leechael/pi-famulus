# pi-famulus CLI

Standalone operations manual for the `pi-famulus` binary.

The pi extension talks to the daemon over a socket. These subcommands are the human and scripting surface for inspection, debugging, and smoke tests. Human-readable tables are **not** a wire contract; use `--json` (on `status`, `sessions`, `ls`, `show`, `top`, `stats`, `events`) for scripts.

From the CLI alone you can answer: what is each session doing and where (cwd), what is running or just finished, why did it end, what did this subagent do, why didn't a notification arrive, and is the system healthy.

## Which command answers which question

| Question | Command |
|---|---|
| Is the daemon healthy? | `pi-famulus doctor` (non-zero exit on any failure), `pi-famulus status` |
| What is each pi session doing, and where? | `pi-famulus sessions` (connected sessions: PID, CWD, running/tasks/agents) |
| What is running / just finished? | `pi-famulus ls [-a] [--session P] [--cwd DIR] [--since 10m] [--json]` (what is running, newest first; `-a` adds connected sessions' finished work; KIND, CWD, STATUS, DUR, EXIT, REASON). A session that exits drops its finished rows from `ls` at once, and drops out of `sessions` too once nothing of it is still running; either way its running work stays listed until it ends, and its agent records, transcripts and events stay reachable until its directory is deleted (`goneSessionRetention`, default 24h; `emptySessionRetention`, default 5m, for a session with no task and no agent record); a finished task's own record can expire sooner under `finishedTaskRetention`, and a finished subagent's record under `finishedAgentRetention` |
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

**Subsequent same-name upgrades while pi sessions run work:** just `install` the new binary. A running daemon notices within a few seconds and upgrades itself in place (see [`upgrade`](#upgrade)); `pi-famulus upgrade` does it now and reports the result. No task is interrupted and no pi session needs a restart (a hosted subagent in the middle of a turn is aborted, see [`upgrade`](#upgrade)); reload or reopen pi sessions only when you also want the new extension code. A `/reload` that loads a different extension version stops the session's running work, like reopening it; a `/reload` with the same version keeps that work running and keeps the extension code already loaded. `/famulus` shows which versions a session runs. This applies to compatible builds under the same name and home, not the one-time transition above.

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

**A home is not portable.** Its records hold absolute paths, and the daemon moves the conversation file a subagent's record names into its own home's `agents/sessions/` (see [Children's conversation files](#childrens-conversation-files)). Do not start a daemon on a copy of another home that is still in use: it moves the original's subagent conversation files into the copy.

**Pager.** On Unix, when stdout is a terminal, `sessions`, `ls`, `show`, `stats`, `top --once` / `top --json`, and `agent` / `events` / `log` without `-f` go through a pager, like git: `PI_FAMULUS_PAGER`, else `PAGER`, else `less`. An empty value is treated as unset and falls through to the next choice, so `PI_FAMULUS_PAGER=` lets `PAGER` take over. A bare `less` runs as `less -FRX`, on top of any `LESS` you set, so output that fits one screen prints and returns at once; a pager given with its own arguments runs as given. `cat` (from either variable) disables paging outright. Piped or redirected output is never paged, so scripts see plain text. Windows does not page these commands yet.

Layout under home:

```
manager.sock
manager.pid
manager.lock           # held by the running daemon for its whole lifetime
manager.spawn.lock     # held by a client while it spawns the daemon
manager.log
events.jsonl           # daemon.start / shutdown / upgrade, session.gc, capacity.changed
config.json            # optional
sessions/<session_id>/events.jsonl                     # and events.jsonl.1 once rotated
sessions/<session_id>/owner.json       # the pi process that owns the session, written by the extension
sessions/<session_id>/tasks/<task_id>.{json,output,stderr}
sessions/<session_id>/agents/<child_id>.{json,jsonl}   # written by the extension
agents/<child_id>.json                 # the daemon's control record of a hosted subagent
agents/prompts/<child_id>.md           # its system prompt
agents/sessions/                       # conversation files of hosted subagents
claimed-sessions.json                  # conversation files a user's pi has opened
session-migration.json                 # directories still to move conversation files from
trash/                                 # directories being deleted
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
pi-famulus mesh peers pause|resume <name|fingerprint|address>   # stop dialling a device; dial it again
pi-famulus mesh reconnect [<name|fingerprint|address>]   # wake mesh dialers & relay immediately, or dial one device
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

`mesh invite`, `mesh rename` and `mesh revoke` write the root's registry, and the root's running daemon takes the change within a moment. It keeps its links and its listener: an invite changes nothing for the machines that are linked, a rename reaches them over the links they have (see [Device names](#device-names)), and a revocation closes the root's link to the revoked device and no other, and forgets the device: the root no longer lists it or dials its addresses, also when another machine still passes them on. The other members are not told of a revocation. They go on listing and dialling the device, and accept it until its credential expires (7 days by default). A change of the identity itself, as `mesh init`, `mesh join`, `mesh leave`, `mesh import-root` and `mesh demote-root` make it, closes every link of that machine; its daemon opens them again under the identity it then has, if it has one.

`mesh leave` keeps the identity it takes away: it moves `messaging/mesh/` to `messaging/mesh-left-<epoch ms>/`, readable by its owner only, and prints the path. The next `mesh leave` replaces it. To undo a leave, move that directory back to `messaging/mesh`; to be rid of the device key, delete it. With `--forget-root` on the root nothing is kept. `manager.log` gets a line that says when the machine left, for which device, and which programs ran the command. While the machine is out of the mesh, `mesh status` says when it left and where the identity is. When the identity disappears in any other way, the running daemon logs that `the mesh identity of device <fingerprint> is gone`, and the machine has to join again.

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
5. `peers`: how many devices are known and how many are connected, then one row for each device with its name, state and address. A connected device shows the address of its link. A device that is not connected shows the address being dialled, or else the one that is retried next, and `(+N more)` for the other addresses recorded for it. An address heard in a LAN beacon or added with `mesh peers add`, where no device has answered yet, is counted as unidentified and listed as `-` after the devices; it gets a name as soon as a device answers there. When two devices go by the same name, as after a machine lost its identity and joined again, each has the first 12 characters of its fingerprint after its name. `(root)` after the address marks the device that is the mesh root (see [below](#which-device-is-the-root)).
6. `remote`: the sessions on other machines that this one can reach.

| State | Meaning |
| --- | --- |
| `connected-outbound` | Linked; this machine dialled the address shown. |
| `connected-inbound` | Linked; the peer dialled this machine. The address is the one recorded for the peer at the IP the link comes from. |
| `connecting` | A dial to the address is in progress or about to start. |
| `backoff` | The last dial failed, or the peer answered and no link was kept; `err=` says why. It is retried after a wait that starts at one second and grows to about 30 seconds while the address cannot be reached. An address whose key gives no pin is not connected to and not retried; `err=` says how to forget it. |
| `standby` | Not dialled, because the device is linked through another of its addresses. |
| `paused` | Not dialled, because of `mesh peers pause`. A link that the device opens is taken. |
| `disconnected` | The link ended; the address is dialled again shortly. |
| `self` | The address leads back to this machine. It is not retried until the mesh restarts. |
| `offline` | No daemon is running; the row comes from the peer book. |

`mesh peers pause` stops this machine dialling any address of a device. It does not end a link, and it does not refuse one: a paused device that is linked, or listed while no daemon runs, has `(paused)` after its address. The pause is kept in `mesh-peers.json` across restarts and upgrades, and is not passed on to other machines. It ends with `mesh peers resume` or `mesh reconnect <device>`, both of which dial the device at once, and when the device is forgotten. `mesh reconnect` without a device leaves paused devices out and says how many. A version before this one ignores the pause, and drops it when it next writes the file. A name that two devices share is refused, with their fingerprints.

#### Which device is the root

The root signs a statement that names the device it is on. It gives it to the machines it is linked to, and they pass it on, so a member that has no link to the root learns it too. `mesh status` and `top` mark that device with `(root)`, and `mesh status --json` has its fingerprint in `mesh.root_device_fp`, also when the device is not in the list of peers. The statement is valid for seven days and the root renews it after half of that. When the root moves to another device, the new root states so and the mark moves. No mark means that the root is not known here: no statement has arrived since the daemon started, or the last one has expired. A root that runs an older version states nothing, so after `transfer-root` to such a machine the other members can show the former root until its statement expires. The mark is for information only: it does not decide what a device may do, or which device is dialled.

`kx=` is the TLS key exchange of the link (`X25519MLKEM768` or `X25519`) and `rtt=` the round trip of the last ping (`<1ms` or `Nms`).

`mesh status --json` prints one row for each address instead of one for each device, with the same states: `peers[].state`, `reason`, `retry_at_ms`, `all_addrs`, and `remote_ip` for a connected device. A row in `backoff` without `retry_at_ms` is not retried: its key is neither a device fingerprint nor a public key, which only a `mesh-peers.json` that was edited by hand can hold, and no dial can be pinned to it. Addresses that peers recorded from an older version stay in `mesh-peers.json`. They are still dialled while their device is not connected, and each one shows why it fails. `pi-famulus mesh peers rm <addr>` forgets the device recorded with that address, with all its addresses; it is recorded again when it next connects, and peers that still hold the old addresses may pass them on again. `<addr>` is an address as `mesh status` shows it, or the IP a device last linked from; a name or a fingerprint is not taken for a device to forget. When the peer book cannot be changed, the command says why.

## Messaging status

Messaging is always on under Linux and macOS; there is nothing to enable. Without a mesh identity and without a relay it reaches the sessions on this machine only: `pi-famulus status --json` reports `messaging.state` as `"localOnly"` with `mesh_state` `"inactive"` and no `error`, and `pi-famulus doctor` reports the bridge as `ok` and names `pi-famulus mesh init` and `pi-famulus mesh join` as the way to reach other machines. An `enabled` key left in `config.json` is ignored, whether it is `true` or `false`, and `pi-famulus config get messaging.enabled` and `pi-famulus config set messaging.enabled <value>` fail with a message that the key was removed. Earlier versions read `"enabled": false` as off, so a machine upgraded with that key runs messaging afterwards, and joins the mesh or connects to the relay if it has a mesh identity or a `relay` section; set `localOnly: true` before upgrading to keep it off the network. Mesh identity is under `stateDir/mesh/`. `server` / `token` / `tlsInsecure` left in `config.json` are not a connection either: they are parsed, ignored and never dialed, and `pi-famulus status --tools --json` reports the ones that are set in `"legacyRelayIgnored"` (see [messaging bridge settings](config.md#messaging-bridge-settings)). Set `localOnly: true` when only same-machine messaging is required.

`pi-famulus status --json` exposes `messaging` and `network` (`mesh`, `relay`, `peers`, `remote_sessions`). `/famulus` and `pi-famulus top` (`5 network` tab) display live mesh/relay state and errors.

`pi-famulus send [--reply-to <session-id>] <to> [message...]` sends from the plain local CLI identity; the removed `--as` flag cannot impersonate a session or endpoint. Registered integrations send only as their bound session. Webhook rows are receive-only targets marked `plaintext: true`: use the exact `webhook/<name>` ID, or `webhook/<name>@<machine>` to choose a particular host. Bare and partial names never select a webhook. A successful webhook send adds `last_hop=unencrypted` on the CLI (`last_hop: "unencrypted"` in MCP results); even HTTPS to the webhook is outside the end-to-end mesh link. For a webhook hosted by a mesh peer, `accepted` means the host queued the POST, not that the endpoint received it; the final outcome is reported as a delivery receipt.

Over a direct mesh link, `accepted` means that the other machine has queued the message in memory, not that the session has it. A clean shutdown there reports a message it never handed on as `dropped`; after a crash the message can be lost with no receipt.

`send` prints `<message-id> <status>`. `pi-famulus message <message-id>` asks the running daemon for the latest status it has recorded for that message and prints it the same way, for example `6f1c… read`, with `last_hop=unencrypted` appended for a webhook. For an id it has no record of, the command prints `unknown message id` on stderr and exits 1. It needs a running daemon and does not start one. How long a record exists depends on the message:

- Most messages are tracked in the daemon's memory. A status is kept for 10 minutes after it last changed, or for up to 24 hours from the moment it became `held`, and it does not survive a daemon restart or an in-place upgrade. At most 4096 messages are tracked this way. Once that many are, each new message drops the tracked message that reached a final status (such as `read`, `refused`, `expired` or `dropped`) longest ago, so a final status can be gone before its 10 minutes are over; if none has a final status, the new message is refused with `receipt history capacity reached`.
- Two kinds of webhook message are recorded on disk instead, in `<stateDir>/mesh/device-ingress.sqlite3`, and are still answered after a restart: a message that a webhook endpoint posted into a session on this machine, and a message sent through the relay to a webhook on another machine. Such a record is removed once 7 days have passed since its message expired. A posted message expires 60 seconds after it was posted. A relayed send expires when the endpoint's listing or this machine's mesh credential does, and at the latest 7 days after it was sent. The daemon removes such records when it starts and then once an hour, with or without a `relay` configured, so a record can stay for up to an hour past those 7 days.

### `agents`

```text
pi/0199aaaa-…   review     idle   castle       /home/me/src/app
pi/0199bbbb-…   build      busy   minis        /Users/me/src/app
claude/7c1e…    notes      idle   leaf.local   /Users/me/notes
```

`pi-famulus agents [QUERY] [--machine NAME] [--harness NAME] [--cwd DIR] [--offline] [--json]` lists the agent sessions this machine can message: its own and those of the other machines. The columns are tab-separated, with no header: id, name, status, machine, working directory. The machine is the device label of the machine the session runs on. This machine's sessions show its own label, or `-` when it is not part of an active mesh. A session known only through the relay is owned by a device fingerprint: it shows that peer's label when the device is also a linked mesh peer, and otherwise the first 12 characters of the fingerprint. A list too large for one reply is cut, and the command says so on stderr; a name or machine given to `send` that the cut list cannot settle is left to the daemon, which has every session.

`QUERY` keeps the rows whose id, name, working directory or (for a remote row) machine contains it, ignoring case. `--harness` keeps one harness, such as `pi`, `claude` or `codex`, `--cwd` the sessions at or below a directory, and `--offline` adds sessions that are not running. `--json` prints the rows as the daemon holds them, with no machine column: a remote row carries `machine_id` and `machine_name`, and a local row usually carries neither.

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

The version carries the commit the binary was built from, so two builds of 0.1.0 differ; `unknown` for a build outside a git checkout. `sessions:` counts the sessions the daemon holds in memory: every connected one, every one that still has work, and up to 512 other disconnected ones. `binary` is the daemon's file, the one an [`upgrade`](#upgrade) execs, which is not necessarily the CLI you ran. Counts include agents (running/finished shells and agents are also shown separately). `agent tokens` sums provider-reported cumulative child usage. If a retained agent record lacks a counter (as in older records), that aggregate is unavailable rather than treated as zero. `input` is exactly provider `usage.input`; `cache read` and `cache write` are separate counters (`usage.cacheRead` / `usage.cacheWrite`), not included in input. Records refresh as child messages finish, and the extension also appends absolute totals in `agent.usage` events for readers of the shared event stream. Human-readable `output tok/s` is cumulative output tokens divided by observed LLM message-in-flight milliseconds; it is omitted until an LLM interval is observed. In `--json`, `agent_tokens.output_tokens_per_second` is `null` until then; cache counters are `tokens_cache_read` and `tokens_cache_write`. `--json` prints the protocol `status` response plus `agent_counts` and `agent_tokens`. With no daemon: `pi-famulus: pi-famulus is not running` on stderr, exit 1 (also with `--json`).

### `sessions`

```text
SESSION   PI_PID STATE     CWD         SINCE    LAST_SEEN RUNNING TASKS AGENTS
0199aaaa  81234  connected ~/src/app   14:02:11 now       2       7     1
```

Connected sessions only (a gone session is listed while it still runs something). When a pi session exits, it leaves the listings at once; its files stay on disk for `goneSessionRetention`, or `emptySessionRetention` when it has no task and no agent record (see [below](#retention-of-gone-sessions)), so `agent` and `events --session` still reach it, and are then deleted. A finished task's own record and output reach `show` for only `finishedTaskRetention` (see below), which can be shorter. `SESSION` is the shortest unique prefix, at least 8 characters. `RUNNING` counts running tasks and agents; a record that says an agent is running while its session is gone is not counted (it cannot be alive).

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

- **task / monitor:** status, exit, reason, session (state, pi pid), command (a record keeps at most 256 KiB of it; the whole command still runs), cwd, pid, start/end/duration, when it was moved to the background, who spawned it (`origin`: `bash-fg`, `bash-bg`, `child-bash` with child and run, `monitor`), output and stderr paths, wake notification emitted → delivered (from the extension's events), its `work_kind`, CPU (user/sys, average cores, peak RSS, or why it was not measured), and the last 10 output lines.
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
- In `5` network, `d` dials the selected peer now and `P` pauses or resumes dialling it, as `mesh reconnect <device>` and `mesh peers pause|resume <device>` do; `r` reconnects all peers but the paused ones. `x` removes the selected peer after confirmation. On the root that is `mesh revoke`; on a member it names the command to run on the root. An address where no device is known is forgotten, as with `mesh peers rm`. The `PEERS` header says when this machine is the root; on a member, `(root)` after the address marks the peer that is, as in `mesh status`.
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

The event log, merged and time-ordered across every session (plus daemon events). Filters: `--session PREFIX`, `--id ID` (matches `id`, `child_id`, or an entry of `ids`), `--since DUR`. `--json` prints one raw event per line with a `session` field added. `-f` follows all files, including sessions that appear later. Malformed lines are skipped, with a count on stderr. A session's `events.jsonl` rotates to `events.jsonl.1` at `logMaxBytes`; `events` and `show` read the current file only.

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
- the retention settings the daemon reads (`goneSessionRetention`, `emptySessionRetention`, `finishedTaskRetention`, `parkedAgentRetention`, `subagentSessionRetention`) are valid durations in `config.json` (`subagentSessionRetention` of at least one day), one line each. `finishedAgentRetention`, which the extension reads, is not checked
- sessions dir size (warn above 100 MiB; task output has no size bound)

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

Replaces the running daemon, in place, with the binary now installed at its path: same pid, every running task keeps running (and later reports its real exit code), clients reconnect by themselves, within tens of milliseconds when no hosted subagent has a process to end. Requests in flight during the switch that are safe to repeat are resent by the clients; a `start` is never run twice, and an input to a hosted subagent (`agent_input`) is not resent and fails. Hosted subagents' processes do not carry over. Before the switch the daemon parks every child that has a process, ends the process group of one still there after 2 seconds, and stops that child's shells, background ones included; if a process cannot be ended, the upgrade is abandoned. A child whose start the pause interrupted is parked. A turn in progress is aborted, and the next message continues the conversation. This holds for upgrades made by this version and later: the first upgrade from an earlier version runs the earlier version's code, which closes the children's stdin at the switch and leaves them to exit on their own.

A shell that is waiting in the load queue at the switch (see [global capacity](global-capacity.md)) is not carried over: it stays listed as queued and does not start. `stop` ends it.
<!-- deferred: carrying the load queue across an in-place upgrade | impact: a shell queued at the switch never starts, and whoever waits for it waits until it is stopped or its own timeout | trigger: a report of a task left queued after an upgrade -->

```text
upgraded in place: 0.1.0 -> 0.1.1 (pid 4321, generation 1, 3 running task(s) kept)
```

- The daemon execs the file at **its own path** (`binary:` in `status`), not the CLI you run. Running `upgrade` from another file (say a fresh `target/release`) prints a note saying so; install the build to that path first.
- The new binary is checked first (`__handover-check`). A missing, broken or incompatible binary stops the upgrade before anything is touched: `upgrade not done, still running 0.1.0: …` (exit 1).
- If the switch itself cannot finish (quiesce over 5s, a child's process that cannot be ended, exec failure), the daemon keeps running the old binary and says why. It closes the connections first, so clients reconnect and resend what is safe to repeat.
- If the new binary cannot restore, it exits and every task is cleaned up, as in a crash (no crash recovery); `upgrade` reports `the manager (pid N) exited during the upgrade`.
- While requests are paused and for 30 seconds after the switch, the daemon does not exit for idleness, and its sweeps remove and move nothing, the move of old conversation files, the cleanup of the archive and the pruning of claims included. The same 30 seconds follow an attempt that was abandoned or failed after requests were paused. Log rotation is not held. A removal under way when the switch starts is waited for; if that takes longer than the quiesce limit, the upgrade is abandoned as above and the daemon keeps serving.
- An upgrade and a shutdown exclude each other: a shutdown decided before the switch abandons the upgrade (`abandoned: the manager is shutting down`). `pi-famulus shutdown` is a request rather than a signal: one the daemon reads after the switch shuts the new program down, and one dropped by the pause fails with an error.
- Do not send the daemon `SIGTERM` or `SIGINT` during an upgrade: wait until `manager.log` shows `upgraded in place`. Measured on a release build, a signal in the first few milliseconds after requests are paused abandons the upgrade and shuts the daemon down cleanly; so does one that arrives while the daemon is waiting for something, such as a hosted child's process to end. Later during the switch, which takes from tens of milliseconds to over a second, it is consumed without effect and the new program keeps serving. Just after the switch, before the new program has installed its handler, it kills the daemon: running tasks die with it, their records still say running until the next start marks them `orphaned`, and `handover.json`, the socket and the pid file are left behind.
- With no daemon running: `pi-famulus is not running; the next client starts the installed binary` (exit 0).
- The daemon does the same by itself when the file at its path changes and settles (checked every 2s). `status` then shows `upgrades: 2 (last: 0.1.0 -> 0.1.1, binary-changed, 3m ago)`, or `upgrades: 1 (last attempt failed 2m ago, cli: …)`; nothing while there has been no upgrade. `status --json` has `generation` and `last_upgrade` (`trigger: "cli"` or `"binary-changed"`).

**What an upgrade does not carry over.** A task that ends while requests are paused keeps its exit code and output, but the daemon sends no completion event for it; an extension finds it ended when it reconnects, and wakes the model for a command it was waiting on. A hosted child in the middle of a turn loses that turn, and the daemon sends the parent session no event saying so; a connected extension looks when it reconnects, and reports the child as interrupted.

**Rolling back to an earlier version.** An earlier version does not look in `agents/sessions/`. A child that it starts again by its id begins an empty conversation, and the request still reports success; the child's file stays in the archive. That version also removes expired data as soon as it starts, with no 30 second hold. Do not roll back while children's conversations matter, or first move their files from `agents/sessions/` back to pi's session directory for the child's working directory.

### `shutdown`

Asks the daemon to shut down gracefully: every running task and every leftover process group of a finished task gets SIGTERM, then SIGKILL after 2s; records end as `manager-shutdown`. Prints `manager shutting down` on stdout; with no daemon, prints `pi-famulus is not running` on stdout and exits 0. The daemon also shuts itself down ~5s after its last client disconnects and no hosted subagent is warm or, once parked, has a process that has not exited (a parked process still there after 30s is ended), after a bounded sweep if none has run yet (see [When the daemon sweeps](#when-the-daemon-sweeps)).

The manager is the parent of every task and there is no crash recovery. Each task runs under a small runner (`pi-famulus __run`) that holds a lifeline to the daemon. If the daemon dies without shutting down (`kill -9`, a panic), every runner sees the lifeline break and takes its process group down: SIGTERM, then SIGKILL after 2s, background children included. The next daemon re-adopts nothing and signals nothing: only records still persisted as `running` are marked `orphaned` with `end_reason: manager-crash`; a command that already exited (even if its guardian runner is still cleaning up leftover children) has a terminal record that stays unchanged.

<!-- deferred: waiting after a daemon crash for an old child process before starting that child again; its wrapper ends it within about 2 seconds | impact: a daemon started inside that window can start the child a second time, two processes on one conversation | trigger: a report of two processes of one child after a crash -->

## Exit codes

| Code | Meaning |
|---|---|
| `0` | Success, including `wait` budget expiry, `stop` on a finished task, `shutdown` with no daemon, and a reader closing the pipe |
| `1` | Error (`pi-famulus: …` on stderr), `status` with no daemon, a `doctor` check failed. A missing session, a missing bridge socket and an unavailable Herdr are errors of this kind |
| `2` | Invalid command line: an unknown command or flag, or a missing argument (the parser's `error: …` on stderr) |

## Retention of gone sessions

A session is *gone* once its pi process disconnects. Gone sessions leave `ls` and `sessions` immediately. Their directory `sessions/<sid>/` (task records and output, agent records and transcripts, `events.jsonl`) is kept after its last write, then the daemon deletes it and forgets its tasks:

| Directory | Kept for | At most |
|---|---|---|
| with a task or an agent record | `goneSessionRetention` (default `24h`) | 2,000 |
| with neither | `emptySessionRetention` (default `5m`) | 256 |

Over a count, the oldest go first. Whatever its age, a directory stays while the session is connected or still owns a running task, a live process group or a live subagent process; while the pi named in its `owner.json` may still be running; while a finished subagent of it owes its completion notice (there is no time limit, and it counts toward neither cap); and while it cannot be read, which the daemon logs.

A directory is moved into `trash/` and deleted there. One written to while it is being removed is put back; if it cannot be, it stays in `trash/` under a `held-` name and the daemon logs it. A directory that cannot be moved to the trash stays where it is, and each sweep logs one line with how many could not be moved and the first error.

<!-- deferred: returning or deleting a `held-` directory in the trash | impact: one that could not be put back, or whose daemon died between the rename and the last look, stays on disk, and what it held is not seen by its pi until moved back by hand | trigger: a report of such a directory, or of the log line naming one -->

<!-- deferred: a limit for a session directory that owes a completion notice | impact: one whose session is never opened again is kept for good | trigger: a report of such directories piling up -->

```json
{ "goneSessionRetention": "24h", "emptySessionRetention": "5m" }
```

in `<home>/config.json`; any duration (`30m`, `7d`, `0s` = at the next sweep). An invalid value makes `doctor` fail and the daemon use that setting's default. The daemon reads its retention settings when it starts.

### When the daemon sweeps

The daemon sweeps every 60 seconds, more often when a retention is shorter than that (at most once a second); the first sweep comes within 10 seconds of a start. At start it empties the trash and applies the task and control-record rules at once; session directories and conversation files wait for the first sweep, so that running pi sessions have reconnected. A daemon about to exit for idleness before any sweep has completed runs a bounded one first: at most 256 session directories, 64 conversation files to move and 256 expired conversations. These limits are on what it removes or moves, not on what it reads: like every sweep it lists all of `sessions/` and of `agents/sessions/`, so its time grows with their size. If there is something to remove, it waits for the moment the first sweep is due. A large sweep works in batches and pauses 1 ms between two, so that waiting requests are served.

<!-- deferred: removing directories no longer in memory when more than about 512 sessions disconnect during one scan of the session directories | impact: that sweep removes none of them; measured, sweeps work at 100 registrations a second and stall at 1,000 a second until the rate falls | trigger: a workload that registers hundreds of sessions a second -->

Measured on one Linux machine with a release build (not guarantees): a start over 100,000 old session directories accepts a client after 0.2 seconds and has removed the backlog within about 20 seconds. How long a request can wait during that removal depends on the storage, because a session directory is renamed while the daemon's state lock is held: the slowest request took about 4 ms with the home on a memory filesystem, about 0.3 s on an NVMe disk, and 1.5 to 5.5 s on a rotational disk that was busy with the removal itself. With many sessions registered and gone, an earlier version's `status` fails from about 18,000 of them; this version answers with about 127 KB at any such count, keeping at most 512 disconnected sessions in memory.

<!-- deferred: not counting a sweep as done when the gate closes between its session scan and its commit | impact: after a failed upgrade the daemon skips the bounded sweep before its idle exit; the periodic sweeps still run | trigger: a report of directories left after an idle exit that followed a failed upgrade -->

<!-- deferred: passing over the files that are always kept before the bound is taken | impact: in a daemon that only ever idles out, 256 expired files that stay (claimed ones) keep the ones after them from being looked at | trigger: a report of expired conversations piling up where pi only runs briefly -->

Nothing is removed from, or moved into, `trash/`, `agents/prompts/` or `agents/sessions/` while that directory is a link; each sweep logs it. While `trash/` is a link, no session directory is removed.

## Retention of finished tasks

A connected session is never swept, so a pi session left open for days would keep every command's record and output, and the daemon loads all of them at startup. Independently of the session, a finished task's files (`<id>.json`, `.output`, `.stderr`) are deleted `finishedTaskRetention` after it ended, in every session, and the task leaves `ls` and `show`. At most 500 finished tasks are kept per session and 2,000 in all; over either, the oldest go. A task whose process group still has members is kept until it empties. Agent records and transcripts and `events.jsonl` are not touched by this rule.

```json
{ "finishedTaskRetention": "24h" }
```

Same duration format, default and `doctor` check as `goneSessionRetention`.

## Retention of subagent records

- **Control records** (`agents/<child_id>.json`, written by the daemon) go `parkedAgentRetention` (default `24h`) after the subagent was parked or finished its last turn, and at most 64 per parent session and 256 in all are kept, the longest parked going first; the counts are applied as soon as a subagent is parked or exits. A subagent with a process, or open in a user's pi, keeps its record. The system prompt goes with it (or in a later sweep if it is under 10 minutes old). The conversation file stays, and the next message to the subagent creates the record again.
- **Agent records and transcripts** (`sessions/<sid>/agents/`) are trimmed by the extension of the session that owns them, after it connects and every 5 minutes: finished records that ended `finishedAgentRetention` (default `24h`) ago, and those beyond the 200 newest. It keeps a record that owes a completion notice, belongs to a run still in memory or with an unfinished subagent, was written by another process that is still alive, or names a subagent the daemon lists as alive. Nothing is removed while the daemon cannot be asked or the session has been taken over. The records of a session whose pi does not return go with its directory. `finishedAgentRetention` is read at each trim, so changing it needs no restart.

## Children's conversation files

A hosted subagent's conversation is a pi session file, `<home>/agents/sessions/<time>_<child_id>.jsonl`. It is kept apart from your own sessions, so it does not appear in pi's session list.

**Claims.** When your own pi (with the extension loaded) opens a subagent's file, the daemon records the path in `<home>/claimed-sessions.json`. That covers a file in `agents/sessions/` and any file named like a subagent's. A claimed file is never moved or deleted by the daemon; the claim survives daemon restarts and is dropped once the file is gone and no such pi has it open. If the subagent is parked, opening its file also takes it over: the subagent belongs to that pi, and the parent's inputs to it are refused, until that pi (and any that opened the file after it) disconnects. A subagent is not started while a user's pi has open a file it would write. A pi without the extension, or in one-shot mode, is not seen: there is no file lock.

**Cleanup.** The daemon deletes a `.jsonl` file directly in `agents/sessions/` once it has not been written for `subagentSessionRetention` (default `60d`). The minimum is `1d`: a smaller value is invalid, so `60d` applies and `doctor` reports it. A number with no unit is seconds, and `m` is minutes, not months (`"60"` is 60 seconds, `"2m"` is two minutes); the other units are `ms`, `s`, `h` and `d`. The `/famulus` settings page refuses a value under `1d`. There is no cap on the files' number or size. It keeps a file that is claimed, open on a connection, named by a control record or about to be used by a starting subagent, of a subagent the daemon still knows, or not a regular file. While the claims cannot be read or written, or an open path cannot be resolved, it deletes none.

**Files from earlier versions.** Earlier versions kept these files among pi's own sessions. The daemon moves them into `agents/sessions/`, at most 1,000 per sweep, from the directories its control records name and, for pi's per-directory session folders, the folders beside them. It moves files named `<time>_ch_<8 hex digits>.jsonl` and leaves one that is a link; belongs to a subagent that is running, starting or in a user's pi; is open or claimed; belongs to a subagent whose record is held by a connected session with an older extension; has been superseded (the record names another existing file, or the archive already has one for that subagent); or was written within the last hour. Across filesystems the file is copied and then removed. A moved file's modification time is set to the time of the move, so its 60 days count from the migration, and the control record is updated. `session-migration.json` lists the directories until nothing is left to move. A one-shot pi starts no daemon, so it moves nothing.

A child's conversation that you continued in your own pi under an earlier version carries no claim, as claims are recorded only by this version and later. After an hour without a write it is moved like any child conversation, so it leaves pi's own session list for that directory, and it is removed once `subagentSessionRetention` (default 60 days) has passed since the move, unless it is opened in the meantime. To keep one, open it once with pi from its new place (which claims it, and a claimed file is never removed), or copy it to a directory outside pi's session folders and the home. To stop the removal altogether, set `subagentSessionRetention` to a long time.

<!-- deferred: removing the hidden temporary copy (`.<name>.copy`) of a move across filesystems that an upgrade or shutdown interrupts | impact: it stays in `agents/sessions/` until that file is copied again, and for good if the source disappears first | trigger: a report of such a file -->

<!-- deferred: a caller that states no `conversation`, for a child whose record is gone and whose file was never moved nor claimed (a link, a duplicate), once the migration has finished and forgotten its directory | impact: it is started on a new, empty conversation | trigger: reports from such callers; one that states `required` is refused instead -->

**Linked directories.** If you make `agents/sessions/` a link, new conversations are written through it, but the daemon deletes nothing there and moves no file into it. The same holds for removals in `agents/prompts/` and `trash/`.

## Storage page (`/famulus` in pi)

`/famulus` has a **Storage** page that shows what each store under the home holds: session directories (with the empty ones and those with content, and within the latter their tasks and agent records), control records, prompts, the conversation archive, the trash, and the total, each with its number of entries, disk use and the ages of the oldest and newest entry. The page is read-only. It scans when opened and again on `r`; Esc stops the scan and goes back. A scan looks at no more than 200,000 entries and takes no more than 5 seconds; numbers it could not complete, because of those bounds or an unreadable directory, are marked `≥`. A store directory that is a link is read through it; no other link is followed. The number of session directories is counted outside the bounds.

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
