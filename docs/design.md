# pi-famulus design document

Version: v0.1 (2026-09-17)
Status: Implemented (milestones M1–M5 done, see §7). Sections describe current behavior unless they say otherwise.

## 1. Background and goals

pi (`@earendil-works/pi-coding-agent`) deliberately leaves subagents, background bash, monitoring, and similar capabilities out of core, delegating them to extensions. This repository implements a standalone pi extension + process-management daemon providing four capabilities:

1. **subagents** — Multiple parallel or sequential executions; synchronous waiting with a foreground budget, automatically switching to asynchronous execution when the budget expires
2. **monitoring** — Create monitoring tasks (command-line event streams), with events actively injected
3. **bash auto-backgrounding** — Automatically move commands to the background when the foreground budget expires, avoiding stuck waits and actively notifying on completion
4. **agent communication and collaboration** — ask/reply/send between parent and hosted child subagents (mailbox in the parent extension)

### Confirmed decisions

| Decision | Conclusion |
|---|---|
| Orchestration expression | Tool-parameter style: parallel `tasks[]` + sequential interpolation in `chain[]` (lain style) |
| Package positioning | An entirely new standalone package. Not compatible with pi-subagents. Cross-session messaging is part of this package and always on under Linux and macOS (it has no on/off setting). A one-shot (print or JSON mode) pi process does not use the daemon (§4.0) and takes no part in it |
| Synchronous strategy | Smart budget mode: wait synchronously by default, automatically switch to asynchronous execution when the foreground budget expires (grok style) |
| Child-agent process model | Each subagent is a `pi --mode rpc` process owned by the daemon, with a normal pi session file kept in `<home>/agents/sessions/`, apart from the user's own sessions (in a one-shot session it runs inside pi, §4.0). The runner seam stays in the extension (budgets, stalls, wakes). See `docs/plans/2026-10-17-rpc-hosted-subagents.md` |
| Process management | Standalone Rust binary `pi-famulus`, machine-wide singleton, conventional paths, isolation through session_id namespaces |
| Manager lifecycle | **Lives while a pi session is connected or a hosted subagent has a process** (warm, or parked with its process not yet exited): zero session connections and no such child → kill remaining tasks → exit. Started under a lock when needed. Never resurrects itself; only clients have spawn authority |
| Manager language | Rust (tokio + usage-rs + serde_json + interprocess + fd-lock) |

### Research sources (findings incorporated; no implementation dependency)

- **lain** (local TS): automatic backgrounding after a 15s foreground budget, durable inbox notifications, ordinal ordering, fail_fast stops only unstarted tasks, child-agent shells forbid backgrounding (waitUntilExit), ask uses a unified request_id
- **claude-code 2.1.201**: timeout switches to background rather than killing, `<task-notification>` user-role injection, Monitor tool (200ms batching / 500 per line / 3000 per batch), bare-sleep interception, 10min stall watchdog, sending a message resumes the agent
- **grok-build** (Rust): single-writer coordinator actor, ChildRunner host seam, 45s foreground budget, admission queues rather than rejects, monitor = file tail + rate limiting, three delivery states: steer/queue/interject
- **pi-subagents 0.68** (cautionary example): lessons from 23k lines—detached-runner evidence chains, pruned-fork summaries, workflowScript VM, dual communication channels; copy none of these
- **pi-intercom 0.12.1** (deprecated): borrow only the daemon singleton spawn flow and idle/busy injection modes; its global single-ask lock and zombie lifecycle are cautionary examples

## 2. Overall architecture

```
pi instance A (session a) ──┐
pi instance B (session b) ──┼── conventional-path socket ──► pi-famulus (Rust, machine-wide singleton)
pi instance C (session c) ──┘                                ├─ process engine: spawn/wait/stop/output
                                                            ├─ hosted agents: residency, retention, RPC relay
                                                            ├─ session_id namespaces
    pi extension (TS, in the parent)                        ├─ dual output writes (bounded memory + full disk log)
    ├─ bash override ────► manager client ──────────────────┤─ event push (task_started/exited/output)
    ├─ monitor tool ────► start + watch output stream        └─ lifecycle: no sessions and no child process → exit
    ├─ task_list/output/stop
    ├─ subagent tool ───► ChildRunner seam (hosted pi --mode rpc, via the daemon)
    ├─ comms ──► daemon relay for child messages; mailbox stays in the extension
    └─ NotifyCenter ──► sole injection outlet (triggerTurn/steer/passive)
```

**Layering**: the manager owns processes, output pipes, and hosted-subagent residency (RPC framing, warm/parked, retention). Conversation content, budgets, rate limiting, truncation, injection, and the comms mailbox stay in the extension. The daemon moves JSONL between the extension and the child; it does not interpret the conversation.

## 3. pi-famulus (Rust)

### 3.1 Singleton and startup

Conventional paths (Unix; Windows uses the named pipe `\\.\pipe\pi-famulus-<fnv1a64>` instead of `manager.sock`, hashed over the UTF-8 of the absolute home with `\` separators, no trailing separator, lower-cased, so lexical case/separator variants of one home reach one daemon — symlink or junction aliases still hash differently). **The base directory can be overridden with `PI_FAMULUS_HOME`** (essential for tests and multi-instance debugging; the CLI also supports the global flag `--home <dir>`, with priority: flag > env > default):

```
~/.pi/agent/pi-famulus/
├── manager.sock          # unix domain socket
├── manager.pid           # {pid, version, started_at} JSON
├── manager.lock          # daemon lifetime lock (flock, held for the daemon's entire lifetime)
├── manager.spawn.lock    # client spawn lock (valid while fd-lock is held)
├── manager.log           # manager's own log
├── config.json           # optional user configuration
├── events.jsonl          # daemon-level events (start/shutdown/upgrade, session.gc, capacity.changed)
├── handover.json         # written only during an in-place upgrade
├── claimed-sessions.json # conversation files a user's pi has opened
├── session-migration.json # directories still to move conversation files from
├── trash/                # directories being deleted
├── agents/
│   ├── <child_id>.json   # control record of a hosted child (daemon)
│   ├── prompts/          # system prompts (extension writes, daemon removes)
│   └── sessions/         # conversation files of hosted children
└── sessions/<session_id>/
    ├── owner.json                    # the pi that owns the session (extension, after it registers)
    ├── events.jsonl                  # the session's event log
    ├── agents/                       # agent records and transcripts
    └── tasks/
        ├── <task_id>.json          # task state
        ├── <task_id>.output        # full merged stdout+stderr stream
        └── <task_id>.stderr        # stderr only, for inspection
```

Startup flow (client side, whether extension or CLI):

1. Connect to the socket; success → `hello` handshake, use it if the version is compatible
2. Transport failure → coordinate spawning through `manager.spawn.lock`. The Rust CLI first waits if the daemon lifetime lock is held, even when socket/pid files are already gone; it may instead reach a healthy successor without spawning
3. Acquired → spawn `pi-famulus daemon` (detached) → poll until the socket is ready → release the spawn lock. Rust uses a 30s socket-readiness attempt inside its 60s startup budget; TS uses the remaining startup budget and tracks the actual child outcome
4. Not acquired → someone else is spawning; poll until the socket is ready
5. Socket exists but cannot be connected to (zombie socket) → same as 2–4: spawn a daemon and let it clean up. **Clients never delete socket/pid files** (otherwise they could delete the socket of a daemon another client just spawned)
6. `hello` rejected because the manager is gracefully shutting down (§3.2) → wait for it to exit, then follow 2–4. Exact protocol (implemented by Rust CLI `client::connect`, tests `d8`/`d8b`/`d8c`/`d8d`/`d8e`/`d8f`):
   - Recognition: the `hello` response is `{"ok":false,"error":{"code":"E_INTERNAL","message":"manager is shutting down"}}` (`id` is the hello's id), then the manager closes that connection. Match exactly on `code == "E_INTERNAL"` and `message == "manager is shutting down"`; other `E_INTERNAL` errors do not qualify. This response returns immediately (the manager still accepts during shutdown), without waiting for the hello timeout
   - Waiting: while `manager.lock` is held, retry `connect + hello` after a 50ms delay, with each probe capped at 2s, without spawning. A successful hello ends the wait and that connection is used: another waiting client may have started a healthy successor during a brief unlocked interval. Exact shutdown refusals and transport errors continue the wait; other protocol errors are returned. The lifetime lock, not pid liveness or a fixed delay, determines when a successor can be spawned: shutdown's process scans and final cleanup can exceed the nominal 2s kill grace under load, and a dead process may remain a zombie. Delete no files
   - Afterwards: when the lock is free, try connecting first; if nobody has started the successor, follow 2–4 (acquire spawn lock → spawn → wait 30s for socket), then reconnect + `hello`. A shutdown refusal on this second hello follows the same wait-and-spawn flow (a socket readiness probe may have reached the retiring daemon). Other failures after the one spawn attempt are returned normally
   - Bound: the entire connect/hello/wait/spawn flow has a 60s real-time deadline. If a daemon never releases its lock, report a startup timeout without spawning a competing daemon

The TS client uses one 10s cold-start budget. A child that is still alive is never
respawned for being slow to become ready. Only a child that exits
zero with the daemon's explicit `pi-famulus already running` message qualifies
for contention retries, with 100ms–1s backoff. After an exact shutdown refusal,
it re-probes hello with a 2s cap rather than waiting on pid liveness; a healthy
probe's actual connection is retained. Other protocol errors are fatal and
never authorize socket/pid cleanup. Reconnect attempts share the outer 27s
reconnect deadline, including readiness and hello. Closing the client cancels
startup rather than permitting a later readiness event to reopen it.

Ownership of `manager.pid` and the socket: daemon identity = the exclusive flock on `manager.lock`, held from startup to exit (released by the OS on a crash; the fd is CLOEXEC and not inherited by tasks). At startup the daemon tries the lock: failure → another daemon exists, print "already running" and exit 0; success → socket/pid files must be stale, remove them, bind, and write the pid. Do not use pid liveness as identity (an unrelated process can reuse a pid). `doctor` follows the same rule: clean stale files only after acquiring the lock.

### 3.2 Lifecycle (hard anti-zombie semantics)

- Each extension connection registers `{session_id, pi_pid}` at `hello`; that connection is the session's control channel. A session id names a directory: 1 to 128 ASCII letters, digits, `-`, `_` or `.`, and not `.` or `..`
- Connection closes (process death necessarily causes this with Unix sockets, including kill -9) → mark that session disconnected
- **Zero session connections and no hosted subagent with a process for 5s → graceful shutdown** (a warm child keeps the daemon up after its parent disconnects, and so does a parked one until its process has exited, whatever it was doing; a parked process still there after 30s is ended, which bounds the wait; child connections do not count as sessions). No connection closes when the last such process exits, so the agent tick starts the countdown. Unless a sweep has completed in this daemon's lifetime, a bounded one runs first (§3.2, "Disconnected-session retention"), and whether the daemon is still idle is asked again after it:
  1. Send SIGTERM to all running tasks (process groups); include tasks whose leader exited but whose group still contains members (background children). A shell still waiting in the load queue has no process: it is cancelled, not signalled
  2. 2s grace → send SIGKILL to **process groups** that may still have members (even with a dead leader, SIGTERM-ignoring descendants are killed)
  3. Persist task state as `killed` (`end_reason: "manager-shutdown"`)
  4. Remove socket/pid files and exit
- During shutdown the manager still accepts new connections but immediately rejects their `hello` (`E_INTERNAL` "manager is shutting down"); clients follow §3.1 step 6, waiting for this manager to exit before spawning a successor rather than hanging until the response timeout
- Background tasks must not outlive the last pi. Reattachment with `pi --resume` works only while "another pi is still alive"
- The manager **never resurrects itself**; only clients (extension/CLI) spawn it when needed
- **The manager is the parent of every task; however it ends, tasks are cleaned up with it (lifeline)**: each task starts with `pi-famulus __run <command>` (runner) as process-group leader; the runner spawns `sh -c <command>` as a child in that same group (`sh.spawn()`; the runner does not exec and remains in the group). At fd 3 the runner holds the lifeline: the read end of a pipe whose write end is held only by the daemon. However the daemon ends (`shutdown`, `kill -9`, panic), the kernel closes the write end; the runner reads EOF → SIGTERM its own process group → 2s → SIGKILL. **The guarantee covers process-group members only**: if a command moves a descendant into a new session (e.g. `setsid`), it leaves this group and the lifeline cannot control it—a known boundary, no isolation provided. **No crash recovery**: a new daemon adopts no tasks at startup (see §3.4).
  - At fd 4 the runner reports the command's real exit code/signal through a status pipe (`exit <code> <alone|linger>` or `signal <n> <alone|linger>`, optionally followed by `cpu_user_us=… cpu_sys_us=… max_rss_kb=…`: `getrusage(RUSAGE_CHILDREN)` right after `sh` is reaped, i.e. the CPU of `sh` and every descendant that was waited for by its parent — except on macOS, where a process that reaped children and then `exec`s loses those children's times, so reported usage may omit descendants that were waited for; readers ignore keys they do not know, and a line without them is still valid, including from an older runner that predates the usage tail). If the command leaves background children (`cmd &`), the runner remains as a guardian, holding the lifeline until it is the group's only member; the daemon treats "status received" as task completion and "runner exited" as an empty process group.
  - The runner blocks SIGTERM (the child unblocks it before exec), so stop/shutdown's group SIGTERM affects only the command and the runner can report how the command ended; only SIGKILL takes the runner itself down, in which case the daemon falls back to the runner's wait status.
  - The lifeline write end has only one holder (`task::lifeline()`, CLOEXEC), making a later in-place exec handover a single-fd operation for that end.
- **In-place upgrades (exec handover, transparent to running work)**: after binary replacement, the daemon `exec()`s the new binary, **keeping the same pid**; every runner remains its child (`waitpid` works normally, exit codes are real), tasks are uninterrupted, and users need not decide "is it safe to upgrade now".
  - Trigger: `pi-famulus upgrade`; or the daemon checks its own executable every 2s (dev/inode/size/mtime), automatically upgrading once a changed file stays stable for another cycle (`trigger: "binary-changed"`). Still install with `install` (new inode, macOS signature cache).
  - Steps: ① preflight: run `<new binary> __handover-check`, which must return the same handover format version; incompatible/broken binaries stop here without changing anything (no retry until that file is replaced). ② quiesce: the accept loop claims the upgrade (from here the idle rule does not shut the daemon down), no further removal or move by a sweep is allowed, every hosted child that has a process is parked (its stdin closes; the process group of one still there after 2s is ended; every exit is waited for and the child's shells are stopped, background ones included) (each holds a pass on a gate, for one removal or one small batch, and the passes handed out are waited for within the quiesce limit), task output pumps pause only between reads, exit waits are suspended, fanout drains already-read content, all client connections close and writers flush; limit: 5s quiesce + 2s flush. The 5s cover the pause, the requests under way and the end of the children's processes. The tasks' pumps, fanouts and exit watches are collected after that wait, however it ended, and outside its limit, so an attempt given up there still holds every task's pipes and reads them again. On timeout, including a gate that cannot be closed or a child's process that cannot be ended in time, abandon the upgrade, close the connections and flush the writers as above (the pause has dropped requests, which only a client that reconnects sends again), and resume the old image, which goes on serving. When the limit runs out while the children's processes are being ended, the shells of the children already parked are not stopped: they go on as ordinary tasks. ③ Write `<home>/handover.json` (versioned: task records, kill requests/reasons, **absolute** timeout and kill-grace deadlines, guardian state, fd numbers), clear CLOEXEC on inherited fds, exec. ④ Exec failure: restore CLOEXEC on fds, continue tasks, record the result in `status.last_upgrade`, and serve normally from the old image. An upgrade abandoned or failed after requests were paused leaves the same 30 s as a completed one (below); one given up before the pause, such as at the preflight, holds nothing.
  - An upgrade and a shutdown exclude each other: a shutdown decided during the preflight or the switch abandons the upgrade. A `SIGTERM` or `SIGINT` that arrives while the upgrade is performed is noticed only where it yields; one noticed there stops the exec and shuts the daemon down.
    <!-- deferred: stopping the shells of the children already parked when the quiesce limit runs out while their processes are being ended | impact: after that abandoned upgrade those shells keep running as ordinary managed tasks until they end or are stopped; no output is lost and no process is left unmanaged | trigger: a report of a child's command still running after an upgrade that was given up -->
    <!-- deferred: a stop signal from the last yield of the upgrade on, which is at the latest the flush of the writers: the snapshot, the synced write of the handover, the shutdown check and the exec do not yield | impact: that SIGTERM or SIGINT is either consumed by the old image and never acted on, so the new one keeps serving, or kills the daemon around the exec, before the new image has a handler: running tasks die with their records still saying running until the next start marks them orphaned, and handover.json, the socket and the pid file are left | trigger: a report of a stop ignored, or of a daemon killed, during an upgrade -->
  - Rolling back: an earlier version does not look in `agents/sessions/`, so a child it starts again by its id begins an empty conversation while the request reports success, and it removes expired data as soon as it starts, with no 30 s hold.
  - Hosted subagents' processes do not survive the upgrade: the new image knows nothing of them, so the quiesce ends them (②) and the new image loads the children as parked. A turn in progress is aborted, and a child whose start the pause interrupted in its handshake is parked, however the upgrade ends. An upgrade from an earlier version runs that version's code, which only closes the children's stdin at the exec and leaves them to exit on their own.
  - Not carried over: a task that ends while requests are paused keeps its exit code and output, but no `task_exited` reaches its session (the extension's reconcile after reconnect finds it); a child's turn in progress is lost with no event that ends the turn (the extension finds the child parked at reconnect and reports it interrupted).
  - Fds inherited across exec: listening socket (**no rebind**; new connections wait in the backlog during handover and are not refused), `manager.lock`, both lifeline ends (closing the write end would clean up all tasks), each task's stdout/stderr/status pipe read ends.
  - The new image restores with `daemon --handover <file>`; restore failure means exit, breaking the lifeline and cleaning up every task—the same semantics as a crash (no crash recovery, no rescue attempt).
  - After restore there is a **30s handover grace** (`handover-grace`), suspending the "zero connections for 5s → shutdown" rule while clients reconnect. During it nothing is removed or moved: not by the session, task and record sweeps or the emptying of the trash, nor by the migration (its state file and temporary copies included), the archive cleanup or the pruning of claims. Log rotation is not held by the gate or by this grace.
  - The measured client-visible disconnection window is 30–46 ms (under parallel test load, with no hosted child to end; one that does not exit adds 2 s); in-flight requests during handover **receive no response**, as connections close directly. After reconnecting + hello, clients resend the requests that are safe to repeat (wait/output/list/watch/status/stop/mark_background, the admission requests, `agent_spawn`/`agent_watch`/`agent_park`/`agent_peers`/`hosted_lookup`) and `start` with the same `key` (see §3.3). `agent_input` is not resent: it fails when the connection is lost, as whether it arrived is not known.
  - A session's pre-handover watches are restored automatically at re-hello, replaying its missed output range `[cursor delivered before handover, current)`, without gaps or duplicates.
  - `status` adds `generation` (in-place upgrades experienced by this pid) and `last_upgrade` (`at, ok, from_version, to_version?, error?, trigger: "cli"|"binary-changed"`).
  - `status` also has an optional `messaging` (`state: "inactive"|"localOnly"|"active"|"unavailable"`, `name`: the machine's device name in its mesh, and outside one `messaging.name` or the hostname, `connected_peers`, and `error?` when the bridge is not running; the `messaging_reconnect` request wakes the mesh dialers and the relay connection; it is refused when no bridge runs, when messaging is local-only, and when the mesh is not active and no relay is configured); `/famulus` and `pi-famulus top` show it, and older managers omit it.
- **One-time name transition**: switching to this project name, binary name, environment namespace, and home directory is a breaking installation change, not an in-place upgrade. Wait for existing work to finish or stop it, close the sessions using the previous installation, and wait for its daemon to exit before reinstalling and reopening sessions. Migrate configuration only into `~/.pi/agent/pi-famulus/config.json`, updating explicit binary/home paths and environment overrides. Do not move runtime state or history wholesale: task and agent records contain absolute output/transcript paths, and moving their directory does not rewrite those references. Keep previous history separately if needed. Subsequent compatible upgrades under the same name and home retain the in-place handover support above.
- **Disconnected-session retention**: sessions leave `ls` / `sessions` immediately after disconnecting, unless they still run something; `sessions/<sid>/` remains after its last write for `goneSessionRetention` (config.json, default 24h), or `emptySessionRetention` (default 5m) when it has no task and no agent record, during which `show` / `agent` / `events` still work (postmortem inspection, `pi --resume`). At most 2,000 and 256 such directories are kept, the oldest going first. Kept regardless: connected sessions and those still owning running tasks, live process groups or live children; sessions whose `owner.json` names a process that may be alive; sessions owing a completion wake (no time limit); directories that cannot be read. Removal is a scan without the state lock, then a commit of at most 256 per hold of the lock that asks again (nothing connected or disconnected since, no work, no live owner, `agents/` unchanged) and renames the directory into `trash/`, emptied off the lock. Between two batches of a sweep the thread sleeps 1 ms with no lock held, as the lock is not fair and a waiting request would otherwise be served only after the last batch. Directories that cannot be renamed stay, and a sweep logs one line with their number and the first error. Sweeps run every 60 s, more often for a shorter retention (at most once a second), the first within 10 s of a start; session directories, migration and the archive start with that first tick, while the trash, tasks and control records are also handled at startup. A daemon idling out before a sweep has completed runs a bounded one first (256 sessions, 64 moves, 256 archived files), waiting for the first tick's moment if there is something to remove. Those are limits on what is removed or moved, not on what is read: every sweep lists all of `sessions/` and of the archive without the state lock, and each batch of the migration lists the archive with it held. Nothing is removed from or moved into `trash/`, `agents/prompts/` or `agents/sessions/` while it is a link. Separately, in every session, connected or not, a finished task's files (record, output, stderr; named from this home, the session id and the task id, never by the path the record holds) are deleted `finishedTaskRetention` (default 24h) after it ended, or sooner over 500 per session or 2,000 in all, unless its process group still lingers. Control records of parked children go after `parkedAgentRetention` (default 24h) or over 64 per parent and 256 in all

### 3.3 Transport and protocol

- Frame: `u32 BE length + UTF-8 JSON payload`, maximum frame 4 MiB. The daemon closes a connection that sends a larger one, so the extension refuses such a request before writing it, naming its size and the limit
- Extension: one long-lived connection per session (multiplexed requests/responses/events); CLI: short-lived connection, closed after a single request-response
- Request: `{"v":1, "id":"<uuid>", "type":"...", ...}` (**all requests, including hello, carry v+id**; examples below omit v/id for brevity)
- Response: `{"v":1, "id":"<uuid>", "ok":true, ...}` or `{"v":1, "id":"...", "ok":false, "error":{"code":"E_*","message":"..."}}`
- Event (server push, no id): `{"v":1, "type":"event", "event":"...", ...}`

**Version compatibility (N−1, a prerequisite for in-place upgrades)**: after an upgrade, running pi sessions still have the previous extension loaded and immediately reconnect with its protocol. Rules:
- Frame version `v` remains 1; only a mismatch here returns `E_VERSION`; hello's `protocol` level is informational, and older levels are accepted normally.
- All new fields are optional (`#[serde(default)]`), taking defaults when older clients omit them; new requests/events must not change existing request/event semantics.
- Tests enforce: an old-protocol hello still works normally after handover.

**Output cursor contract**: an output event's `next_cursor` and an `output` request's `cursor`/`next_cursor` share the same **monotonically increasing byte offset** (in the merged `.output` stream). An output event covers `[next_cursor − bytes(chunk), next_cursor)`. Chunk boundaries are UTF-8 safe (events hold back incomplete trailing bytes, carrying them across handover). Calling `output` at the end returns an empty chunk and `next_cursor == cursor` (caught up). Clients use these byte ranges to deduplicate/trim their own `output(cursor)` catch-up reads and post-handover replays.

**`start` idempotency**: `start` may carry an optional client-generated `key`; resending the same key within the same session returns the first task started, without starting another; keys survive in-place upgrades.

**Supplemental rulings (2026-09-17)**:
- `kind:"shell"` commands are interpreted by a shell: Unix always uses `/bin/sh -c`; Windows uses pi's shell: `PI_FAMULUS_SHELL` from the manager's environment, else Git Bash (`%ProgramFiles%\Git\bin\bash.exe`, then `%ProgramFiles(x86)%`), else a `bash.exe` on PATH outside `System32` (not WSL), each run as `-c <command>`; with no bash found (or `PI_FAMULUS_SHELL` naming `cmd`), `cmd.exe /d /s /c "<command>"` with the command verbatim
- Omitting `env` from `start` → the child inherits the manager's own environment (the extension always explicitly passes the complete env)
- `stop` response = signal sent (SIGTERM→2s→SIGKILL flow started); the state change is determined by `task_exited`; killed tasks' `task_exited` carries `exit_code:null, signal:"SIGTERM"|"SIGKILL"`
- CLI output is human-readable tables (not a contract); successful `shutdown` exits 0
- Protocol 6 adds hosted-subagent requests (`agent_spawn`, `agent_input`, `agent_watch` / `agent_unwatch`, `agent_peers`, `agent_park`, `agent_takeover`, `agent_comms`, `agent_comms_reply`, `agent_ui_response`, `hosted_lookup`, `agent_cache`). `agent_spawn` and `agent_input` carry `conversation`, and `agent_spawn` also `session_file`, the conversation file the caller means (§4.6, "Starting and sending to a child"). `hello.role` is `parent`, `cli`, or `child`; any other string is `E_BAD_REQUEST`. `agent_cache.lifetime_ms` and `hello.pi_version` are stored on the hosted agent and included in `agent_state` (and therefore in `pi-famulus top`).

#### Message definitions

**hello** — Must be the first message after connecting:
```json
→ {"type":"hello", "client_kind":"extension", "session_id":"<pi session id>", "pi_pid":1234, "cwd":"/path",
   "extension_version":"0.3.0", "protocol":2}
→ {"type":"hello", "client_kind":"cli"}
← {"ok":true, "version":"0.1.0", "pid":4321, "started_at":1726...}
```
- `extension` must carry `session_id` + `pi_pid`; thereafter this connection receives that session's events
- `session_file` is optional: the session file this pi has open. It is recorded for the life of the connection. A file of a hosted child (in `agents/sessions/` or named like one) opened by a user's pi is claimed in `claimed-sessions.json`, and a parked child whose file it is belongs to that pi until it disconnects (`driver: external`). A claimed file is never moved or deleted by the daemon (see [cli.md](cli.md#childrens-conversation-files), which also covers the cleanup of the archive and the move of files from earlier versions)
- `cwd` is optional (backward compatible). The extension includes the session cwd in hello; the manager stores it in the session and returns it in status/sessions. Older clients omitting it can still handshake
- `extension_version` (string) and `protocol` (integer) are optional: the manager stores them per session and returns them in `status.sessions`; `doctor` uses them to check that each connected session's protocol matches the manager. `protocol` is a feature level: 1 = original §3.3, 2 = observability contract (origin / mark_background / stop.reason / end_reason / events.jsonl), 3 = in-place upgrade (`upgrade`, status's `generation`/`last_upgrade`/`exe`, start key, resend after reconnect), 4 = machine-wide agent admission RPCs (`acquire_agent` / `release_agent`, now no-op grants); 5 = historical per-kind budgets (ignored). Shell load scheduling uses `maxLoad`. 8 = the session takes `id@<fingerprint>` as an address: a Direct delivery to a pi session below 8 names its sender by the bare id (Relay deliveries are always device-qualified). The extension advertises its maximum; its effective level is `min(client maximum, manager maximum)` from the hello response. Below level 5 it omits `work_kind` and uses immediate v4 admission; a v5 manager also honors a v4 client's no-kind/no-queue semantics. CLI `upgrade` sends no request to a manager below level 3 and directly asks for a one-time restart. Omitted = older extension
- Duplicate hello for the same `session_id`: new connection wins; the old connection receives `{"type":"event","event":"session_rebound"}` and is closed by the server. A client told so does not connect again, and its queued requests fail
- `cli` carries no session; it can access cross-session read-only/management operations

**start** — Start a process:
```json
→ {"type":"start", "kind":"shell"|"monitor", "command":"...", "cwd":"...",
   "env":{...}, "run_in_background":false, "timeout_ms":null,
   "origin":{"via":"child-bash", "child_id":"ch_…", "run_id":"run_…"}}
← {"ok":true, "task_id":"sh_a1b2c3d4", "pid":5678}
```
- `session_id` comes from the connection binding
- `env` is the child's **complete environment** (the client constructs it; the extension passes `process.env` + injected `PI_*`)
- `timeout_ms`: hard kill ceiling; `null` = unlimited (default for background tasks)
- `run_in_background:true` is only a semantic marker (the client no longer waits); manager behavior is unchanged
- `origin` is optional, recording the initiator: `via` is `"bash-fg"` (foreground bash, possibly backgrounded later) | `"bash-bg"` | `"child-bash"` (child agent's bash, with `child_id`/`run_id`) | `"monitor"`; the manager stores it unchanged in TaskRecord (new values do not make start fail)
- task_id format: `<kind prefix>_<8 hex digits>`; prefixes `sh` (shell) / `mon` (monitor) / future `ag` (agent)

**wait** — Wait for exit (within a budget):
```json
→ {"type":"wait", "task_id":"sh_a1b2c3d4", "budget_ms":20000}
← {"ok":true, "done":true, "exit_code":0}
← {"ok":true, "done":false}                  // budget expired, task keeps running
```

**output** — Read output incrementally:
```json
→ {"type":"output", "task_id":"sh_a1b2c3d4", "cursor":0, "max_bytes":65536}
← {"ok":true, "chunk":"...utf8-lossy...", "next_cursor":12345, "status":"running",
   "exit_code":null, "total_size":23456}
```
- cursor is a byte offset; use `next_cursor` for the next incremental read
- chunk is a UTF-8 lossy string; v1 does not preserve binary data faithfully
- Chunk boundaries never split UTF-8 characters: cut points back up to character boundaries, introducing no U+FFFD for valid text and skipping no bytes (`next_cursor` points to the first unsent byte). Incomplete trailing sequences are held back while the task is running. If the first character itself exceeds `max_bytes`, send it whole (chunk can exceed the cap by at most 3 bytes); `max_bytes:0` returns an empty chunk
- JSON-escaped chunk size is constrained by the frame limit (control characters escape to 6 bytes); responses never exceed 4 MiB. Any response that cannot fit in one frame becomes an `E_INTERNAL` error, with the connection remaining usable
- `watch`'s `output` events obey the same character-boundary rules

**mark_background** — The extension notifies the manager when moving a task to the background (foreground budget exhausted or run_in_background):
```json
→ {"type":"mark_background", "task_id":"sh_a1b2c3d4"}
← {"ok":true}
```
The manager records `backgrounded_at` (ms) in TaskRecord; only the first value is kept; no-op if the task has ended.

**stop**:
```json
→ {"type":"stop", "task_id":"sh_a1b2c3d4", "reason":"tui"|"cli"|"tool"|"timeout"|"rate-limit"|"session-end"}
← {"ok":true}
← {"ok":true, "already_ended":{"status":"completed", "exit_code":0}}   // task had ended; nothing was signalled
```
`reason` is optional (defaults to `"tool"`, compatible with older extensions); unknown values → `E_BAD_REQUEST`. CLI `stop` sends `"cli"`.
SIGTERM process group → 2s → SIGKILL (sent to the group even if its leader exited). Terminal state `killed`. A shell that is waiting in the load queue has no process and is cancelled instead: it leaves the queue, ends `killed`, never starts, and its waiters are told. The same holds when its session shuts down, when the hosted subagent that owns it fails or is ended for an upgrade, and when the daemon shuts down. The daemon never signals process group 0 or pid 1. For an ended task with leftover background children, `stop` also cleans up its group without changing its status. An ended task with nothing left is a no-op: still `ok`, with `already_ended` (`status`, `exit_code`, and `signal` when set) so callers do not report a stop that never happened.

**end_reason** (TaskRecord and `task_exited` event): why a task ended, one of
`exited` (natural exit, any code) | `timeout` | `stopped:tui` | `stopped:cli` | `stopped:tool` | `rate-limit` | `session-end` | `manager-shutdown` | `manager-crash` | `shell-start-failed` | `shell-start-hung`.
Mapping: stop with reason X → `stopped:X`, except timeout / rate-limit / session-end map to themselves; `timeout_ms` expires → `timeout`; `shutdown_session` → `session-end`; graceful manager shutdown → `manager-shutdown`; manager dies without shutdown (kill -9, panic), next daemon startup marks still-running records `orphaned` → `manager-crash`. First reason wins (shutdown after stop does not overwrite `stopped:cli`). Windows only: a natural exit is `shell-start-failed` only when all three hold — a crash status (0xC0000005-style), an MSYS start-up marker (`add_item (`, `msys-2.0.dll`), and at most 4096 bytes of output. That is a likely startup crash, not proof the command never ran (a nested shell can hit it after side effects). No output and nothing but the shell in the job for 20s → killed as `shell-start-hung` (Git Bash start-up race, git-for-windows/git#6368). That watch is a heuristic: a silent builtin-only command has no child process either, so it is killed the same way. Posix shell starts are serialized on Windows one at a time, but only among daemons in the same logon session (named mutex `Local\pi-famulus-shell-start`; a `Global\` mutex needs SeCreateGlobalPrivilege, which an interactive process does not have). Each start holds the next for at most 500ms.

The `signal` field (`task_exited` event and TaskRecord) is a signal-name string, e.g. `"SIGTERM"` / `"SIGKILL"`; `null` on normal exit. Numbers written by older versions still load (converted to names).

**list**:
```json
→ {"type":"list", "all":false}
← {"ok":true, "tasks":[{...TaskRecord}]}
→ {"type":"list", "all":true, "paged":true, "after":"<next>"}   // pagination
← {"ok":true, "tasks":[...], "next":"<started_at>/<task_id>"}  // no next = last page
```
- Extension connection: own session only; CLI connection: `all:true` or an explicit `session_id` can inspect all
- Optional server-side filters (all additive; omitted fields preserve the full session view): `task_ids` (exact id lookup), `exclude_child_bash` (drop `origin.via == "child-bash"`), `running_only` (drop terminal tasks), `ended_since_ms` (drop terminal tasks whose `ended_at < cutoff`), and `include_ids` (always retain specific tracked ids across `exclude_child_bash` / `running_only` / `ended_since_ms`)
- Sorted by `(started_at, task_id)`. Without `paged`, return the whole table in one frame, or `E_INTERNAL` if it exceeds 4 MiB; with `paged:true`, fill each page to the frame budget (at least one record), include `next` if more remain, and use it as `after` for the next page. The cursor is the last record's `started_at/task_id`, so deletion between pages does not shift subsequent records. Both the extension and CLI `sessions` / `ls` / `show` / `kill-session` fetch pages; older daemons unaware of `paged` or the filter fields ignore them and return no `next`, so callers still fetch once

**watch / unwatch** — Subscribe to a task's output-stream events:
```json
→ {"type":"watch", "task_id":"mon_x"}
← {"ok":true}
// subsequent server pushes:
← {"type":"event", "event":"output", "task_id":"mon_x", "chunk":"...", "next_cursor":100}
```

**shutdown_session** — Stop all tasks in this session:
```json
→ {"type":"shutdown_session"}
← {"ok":true, "stopped":["sh_a","mon_b"]}
```

**upgrade** (CLI only, protocol ≥3):
```json
→ {"type":"upgrade"}
← {"ok":true, "from_version":"0.1.0+066598ae00", "generation":0}
```
Ask the daemon to upgrade in place to the current file at its own path (quiesce → exec → restore, same pid). The response confirms only "started", not success. Read the actual outcome from `status.generation` (+1 per successful upgrade) and `last_upgrade` (below). The upgrade quiesces and closes the current connection; the CLI reconnects to the same pid following §3.2, and `start`'s `key` makes resent requests idempotent. Errors: non-CLI connection → `E_FORBIDDEN`; manager shutting down or another upgrade underway → `E_INTERNAL`. Managers below protocol 3 have no such message; the CLI checks `status.protocol` first and, below 3, sends no request and directly asks for a one-time restart.

**status** (read-only, both CLI and extension):
```json
→ {"type":"status"}
← {"ok":true, "version":"0.1.0+066598ae00", "pid":4321, "uptime_ms":3600000, "protocol":5,
   "session_counts":{"connected":1,"disconnected":0,"total":1},
   "generation":1, "exe":"/usr/local/bin/pi-famulus",
   "last_upgrade":{"at":1726...,"ok":true,"from_version":"0.1.0+abc1234500",
                    "to_version":"0.1.0+066598ae00","trigger":"cli"},
   "sessions":[{"session_id":"...","pi_pid":1234,"connected":true,"cwd":"/path",
                "extension_version":"0.3.0","protocol":2,"connected_at":1726...,"last_seen":1726...}],
   "task_counts":{"running":2,"terminal":5},
   "agent_capacity":{"used":2,"total":8,"by_kind":{"test":{"used":1,"total":2},"test-suite":{"used":1,"total":2},"build":{"used":0,"total":8},"lint/type":{"used":0,"total":8},"other":{"used":0,"total":8},"git":{"used":0,"total":8},"read/search":{"used":0,"total":8}}}}
```
`status` takes two optional flags, both `true` when omitted: `include_sessions:false` leaves the `sessions` list empty, and `include_disconnected:false` lists only connected sessions and those with work. The list takes at most 2 MiB of the frame: connected sessions first, then those with work, then the others, the latest seen first; a list cut by that budget sets `sessions_truncated`. `session_counts` counts every session in memory, listed or not. The daemon holds at most 512 disconnected sessions without work in memory and drops the longest unseen; their files stay, and a session that reconnects is registered again. `warm_agents` lists the ids of the hosted children held as alive (warm, or with a process that has not exited). The extension asks for no session list, and `top` for no disconnected sessions.

`status.load_scheduler` reports 1-minute load, virtual load, effective load, configured/effective `maxLoad`, ncpu, and running/queued/reniced shell counts. `agent_capacity` is omitted.
`protocol` is the manager's protocol level; `connected_at` = this manager's first hello from that session (unchanged on reconnect); `last_seen` = most recent request or disconnect (current time while connected). `generation` is this pid's count of in-place upgrades, starting at 0. `last_upgrade` is the latest upgrade attempt (success or failure), omitted if none; `error` (only on failed upgrades) explains why the switch did not happen and the daemon still runs the old binary; `trigger` is `"cli"` (`pi-famulus upgrade`) or `"binary-changed"` (the daemon noticed its file was replaced). `exe` is the daemon's own binary path: an upgrade `exec()`s the current file there, which is not necessarily the requesting CLI's own path (`pi-famulus upgrade` notes when they differ).

**Agent admission** (extension, protocol ≥4):
```json
→ {"type":"acquire_agent", "child_id":"ch_…"}  // protocol 4: immediate global grant/rejection
→ {"type":"acquire_agent", "child_id":"ch_…", "work_kind":"test-suite"}  // protocol 5
← {"ok":true, "granted":true}
← {"ok":true, "granted":false, "rejection":"global_capacity"}
→ {"type":"cancel_acquire_agent", "request_id":"<pending acquire id>", "child_id":"ch_…"}
→ {"type":"release_agent", "child_id":"ch_…"}
```
Protocol 5 preserves the immediate `global_capacity` rejection when the machine budget is full. If global capacity is available but the named kind budget is full, the acquire response remains pending in a bounded queue (64 children per session, 256 daemon-wide) and is later answered using the original request id. Overflow returns `capacity_queue_full`; up to eight request ids for an already queued child share its waiter, with further aliases rejected as `capacity_queue_full`. The scheduler scans for the earliest eligible waiter, preserving FIFO within each kind without head-of-line blocking other kinds. The extension retries an outstanding acquire every 3 s with the same id; if the queued grant cannot enter the bounded output channel, the daemon keeps it and re-serves it on the session's next request. Cancellation must match the permit's owning request id; a cancel-before-acquire tombstone consumes one racing frame, and a later retry with that id is treated as a new acquire. A protocol-4 client gets the immediate, global-only behavior even from a protocol-5 manager. CLI `capacity_changed` is sent after a persisted runtime budget update so an increase wakes newly eligible waiters; it is CLI-only.

**shutdown** (CLI): trigger the same graceful shutdown as "zero connections".

#### Events

| event | Fields | Push condition |
|---|---|---|
| `task_started` | task_id, kind, command, pid, ts | Always (to owning session) |
| `output` | task_id, chunk, next_cursor, monitor_records?, monitor_records_dropped? | Only after watch; optional Rust-framed monitor records, see [metadata v1](../manager/MONITOR_OUTPUT.md) |
| `task_exited` | task_id, exit_code, signal, duration_ms, output_path, output_size, ts, end_reason | Always (except orphan marking during crash scan, below) |
| `session_rebound` | — | To the replaced old connection |

**Oversized events.** An event that does not fit a frame is cut instead of being dropped; an `agent_rpc` or `agent_ui` payload nested more than 64 levels deep is treated the same way.

| Event | How it is cut |
|---|---|
| `agent_rpc` | The payload is trimmed step by step until it fits; what identifies the record (type, ids, role, tool name, stop reason, error flags, usage) is kept; the record is marked `payload_truncated` with `original_bytes` |
| `agent_ui` | Only `id` and `method` are kept, with `truncated` and `original_bytes` |
| `output` | `monitor_records` are left out and `monitor_records_dropped` says how many; `chunk` is whole |
| Cross-session messages | Not cut; the sender gets an error |
| Others | Free text is cut to 64 KiB, ids, names and paths to 4 KiB |

<!-- deferred: refusing ids over 4 KiB where they come in; only an event too large for a frame has them cut | impact: a decision request with such a `request_id` is named by a cut one, so the reply finds nothing and the child waits out the 10 minutes | trigger: a client that makes ids that long -->

Note: `task_exited`'s "always" means while the daemon lives. When the crash scan (§3.4) marks still-running records orphaned, it **pushes no events**—the old daemon is dead, with no session to push to. Clients learn the change through `list` after reconnect (the extension's reconnect reconcile) or `wait`; do not wait for an event that will never arrive.

#### Event log (events.jsonl)

- File: `<home>/sessions/<session_id>/events.jsonl`, append-only, one JSON object per line; sessionless daemon events go to `<home>/events.jsonl`
- Each line < 4 KiB (including newline): overlong string fields are truncated (ending in `…`) with `"truncated":true`; `src`/`type`/`ts` are never truncated. Each line is written with one O_APPEND `write`, so concurrent manager/extension appends cannot interleave
- Common fields: `ts` (ms), `src` (`"manager"` | `"extension"`), `type`, `id?` (task/child id), plus type-specific fields
- Manager writes: `session.connect {pi_pid, cwd, extension_version, protocol}`, `session.disconnect {reason: closed|rebound}`, `task.start {kind, command(≤200 characters), origin, pid}`, `task.background {after_ms}`, `task.stop {reason}`, `task.exit {exit_code, signal, end_reason, duration_ms, cpu_user_ms?, cpu_sys_ms?, max_rss_kb?}` (including orphaned and force-ended tasks at shutdown), `capacity.changed {budget:"max-agents"|"max-<work-kind>", previous, total}` when `pi-famulus config set max-agents` or a per-kind setting changes the persisted budget, `daemon.start {pid, version, protocol, orphaned, loaded}` / `daemon.shutdown {pid, killed_tasks}` (also in manager.log)
- Extension writes: `wake.emit {kind, ids[], batch}`, `wake.deliver {kind, mode: trigger|steer|passive}` (passive = `triggerTurn:false`, no new turn: clean monitor exit within 2s of an event, leftover lines and exit from a monitor stopped by the model), `wake.inject {kind, ids[], as_of?, lag_ms?}` (the wake entered the model's context: pi's extension `message_end` for the custom message, emitted right before it is pushed into the agent's context, for steered and turn-triggering wakes; `lag_ms` = inject time − `as_of`. Passive wakes never reach extension `message_end`; they are appended when sent, which the NotifyCenter does only while the agent is idle, so their `wake.deliver mode=passive` is the proxy), `wake.dedupe {id}`, `monitor.drop {id, lines}`, `monitor.stop {id, reason}`, `agent.start {child_id, run_id, name, agent, work_kind, queue_ms, model}`, `agent.settle {child_id, status, work_kind, error?, stalls?, queue_ms?, duration_ms}`, `agent.usage {child_id, tokens_input, tokens_output, tokens_cache_read, tokens_cache_write, llm_ms, tool_ms, queue_ms, wall_other_ms, wall_approximate}` (absolute cumulative totals, refreshed on child message/tool activity; `tokens_input` is exactly provider `usage.input`; cache read/write are separate; output tok/s = output tokens / observed LLM ms × 1000), `agent.stall {child_id, attempt}` (written on **every stall detection**, including before auto-resume; does not mean failure—use `agent.settle` with error=stalled to determine failure), `agent.overrun {child_id, run_id, reminder, elapsed_ms, budget_ms, shell_task_id?, shell_elapsed_ms?, output_bytes?, growing?}` (soft deadline passed, child keeps running; one per reminder, see §4.6 child lifecycle), `agent.timeout {child_id}` (only the opt-in hard ceiling `hardTimeoutMs`; the child was aborted), `decision.request/reply/timeout {child_id}`
- Readers (CLI `events`/`show`/`sessions`) skip unparseable lines or lines missing `ts`/`type`
- Retention: stored with the session directory. A session's log rotates to `events.jsonl.1` when a line the manager writes finds it at `logMaxBytes`, one old file being kept; the CLI reads the current file only. The daemon-level log rotates with `manager.log`
  <!-- deferred: checking a session log for rotation when the extension appends to it; it is checked only when the daemon writes a line | impact: in a session where only the extension writes, the file is over `logMaxBytes` until the daemon next writes to it | trigger: a report of an oversized session log -->

#### Agent records (extension-owned, `<home>/sessions/<sid>/agents/`)

- `<ch>.json`: `{child_id, run_id, session_id, name, agent, work_kind, queue_ms?, model?, status, started_at, ended_at?, error?, attempts?(total generation count, written only if >1), end_reason?(completed|failed|model-error|stalled|timeout|interrupted|disposed), prompt_head(task prompt only, no agent preamble, ≤2000), result_tail(≤2000), tool_calls, tokens_input?, tokens_output?, tokens_cache_read?, tokens_cache_write?, llm_ms?, tool_ms?, wall_other_ms?, wall_approximate?, transcript}`. Token totals count provider-reported assistant message_end usage (`input` stays as reported; cache read/write remain separate); `llm_ms` sums assistant message_start..message_end intervals, `tool_ms` sums tool_execution_start..tool_execution_end, and `queue_ms` sums admission waits. Time outside observed boundaries is retained as `wall_other_ms` and marked approximate, never guessed into LLM/tool.
- A record also carries `writer_pid` (the process that last wrote it) and `had_conversation` (the child has answered at least once; never cleared), and `wake_due` while a completion notice is owed. The extension of the owning session trims finished records and their transcripts after its first registration and every 5 minutes: those past `finishedAgentRetention` (default 24h) or beyond the 200 newest, keeping any that owes a notice, belongs to a run in memory or with an unfinished child, was written by another live process, or is in the daemon's `warm_agents`; nothing is removed when the daemon cannot be asked or another connection has taken the session over
- `<ch>.jsonl` transcript: one message per line `{role, text, tool?, args?, isError?, ts}`, appended live
- The CLI only reads these files (`ls`/`show`/`agent`/`log`); if a record says running but its owning session is disconnected, the CLI treats it as `interrupted` and `doctor` reports a stale record

#### Error codes

`E_NOT_FOUND` / `E_BAD_REQUEST` / `E_VERSION` / `E_SESSION_REQUIRED` / `E_FORBIDDEN` (the caller exceeds its authority, or the child is in another's hands) / `E_NO_SESSION` (the child has no conversation for text that goes on from one) / `E_SESSION_EXISTS` (the child has, or may have, a conversation, for text that assumes none) / `E_INTERNAL`

### 3.4 Task model and state machine

```
running ──exit 0──► completed
       ──exit≠0──► failed
       ──stop────► killed
       ──manager crash (marked at next startup)──► orphaned
```

- A record keeps at most 256 KiB of `command`, ending in `…` when cut; the whole command still runs. A record saved whole by an earlier version is cut when loaded
- TaskRecord (on disk `<task_id>.json`): `{task_id, session_id, kind, command, cwd, pid, status, exit_code, signal, started_at, ended_at, output_path, output_size, origin?, backgrounded_at?, end_reason?, cpu_user_ms?, cpu_sys_ms?, max_rss_kb?}` (`origin`…`end_reason` added by the observability contract, the last three by CPU accounting; all optional, older records still load). The CPU fields are set at exit from the runner's report and absent when there was none: the runner was SIGKILLed with its group (`timeout_ms`, a stop that outlived its grace), the record predates them, or an older runner (still running after an in-place upgrade) wrote a valid status line with no usage tail. They cover the command's wait chain only; a process that escaped it (`setsid`, an unwaited `&`, a worker orphaned when its parent died first) is not counted. On macOS, a process that reaps children and then `exec`s loses their times, so reported usage may omit descendants that were waited for. `max_rss_kb` is the peak of the single largest process, not a sum. Live daemon responses may additionally carry `live_cpu_user_ms`, `live_cpu_sys_ms`, `live_cpu_percent`, `live_cpu_sampled_at`, and `live_cpu_stale` while a task runs. The totals and percent are refreshed about every 5 s from currently visible Linux process-group members, are best-effort, and are never persisted. `live_cpu_sampled_at` is the epoch-millisecond timestamp of the last successful sample; `live_cpu_stale` is true when the latest sampling attempt failed (the last successful timestamp and cumulative totals are retained, but the live rate is unavailable). The percent is CPU time gained in the last sample interval divided by elapsed monotonic wall time (100% = one core). These optional response-only fields did not change `protocol`; every reader ignores unknown fields.
- Output: in-memory ring buffer (64KB) + full append-only disk log; `output_size` increases monotonically
- **Startup after a crash (no crash recovery)**: read the state directory. Still-running records belong to a daemon that died without shutdown; its runners have already seen the lifeline break and cleaned up their process groups (§3.2), leaving nothing to adopt: mark records `orphaned` (`end_reason:"manager-crash"`, `ended_at` set to startup time), persist them, and recover `output_size` from file length. **Send no signal to pid/pgid from old records** (pids may have been reused).

### 3.5 CLI (inspection and management, user-facing)

Single binary, `pi-famulus <subcommand>`; everything except `daemon` is a client. Full manual: `docs/cli.md`.

```
pi-famulus daemon [--foreground]        # run in foreground (used when spawned)
pi-famulus status [--json]              # version/protocol/uptime/sessions/task and agent counts; never starts daemon
pi-famulus sessions [--json]            # connected sessions (also disconnected ones with running tasks)
pi-famulus ls [--session P] [--cwd D] [--since DUR] [--json]   # all work of connected sessions + anything still running
pi-famulus show <id> [--json]            # any sh_/mon_/ch_/run_ id, fuzzy matching
pi-famulus agent <ch_id> [--full] [-f]   # render agent transcript
pi-famulus events [-f] [--session P] [--id X] [--since DUR] [--json]
pi-famulus log|tail [ID]                # manager.log / task output / agent transcript
pi-famulus output|wait|stop <id>         # stop errors on agents (children run inside pi)
pi-famulus kill-session <session_id>
pi-famulus doctor                       # health checks; any FAIL → exit 1
pi-famulus shutdown
```

This list is partial; `top`, `stats`, `config get/set`, `upgrade`, `start` and `completion` are described in `docs/cli.md`.

### 3.6 Rust structure

```
manager/
├── Cargo.toml
└── src/
    ├── main.rs       # entry point and subcommand dispatch
    ├── cli.rs        # usage-rs CLI declarations
    ├── daemon.rs     # listener, accept loop, connection registration, zero-connection shutdown
    ├── proto.rs      # frame codec + serde message types
    ├── ipc.rs        # Unix domain socket / Windows named pipe
    ├── task.rs       # spawn (via runner, process groups), lifeline, output tee
    ├── runner.rs     # `__run`: task process-group leader, lifeline, status reporting, leftover-child guardian
    ├── sys/          # OS process-control seam: mod.rs, unix.rs (setsid, kill(pgid), liveness), windows.rs (Job Objects)
    ├── handover/     # in-place exec upgrade: mod.rs, unix.rs
    ├── registry.rs   # task registry + session namespaces + disk persistence
    ├── lifecycle.rs  # spawn lock, pid claim, startup scan after crash (mark orphaned)
    ├── capacity.rs   # machine-wide agent-slot budget and per-kind limits
    ├── gc.rs         # retention rules: what expires, the session and archive scans (daemon/retention.rs runs the sweeps)
    ├── clock.rs      # the daemon's time source for its own timers
    ├── workkind.rs   # shell-command work-kind classifier
    ├── stats.rs      # `stats`: shell time and CPU by agent / work kind
    ├── client.rs     # CLI: connect/spawn flow, daemon commands, log/tail, doctor
    ├── inspect.rs    # CLI: status/sessions/ls/show/agent/events and data layer
    ├── events.rs     # events.jsonl writes (manager) and reads (CLI)
    ├── pager.rs      # CLI pager
    ├── fmt.rs        # display width (CJK), durations, local time
    ├── winpath.rs    # Windows path normalization for the named-pipe identity
    └── out.rs        # stdout that exits quietly with 0 when a pipe closes
```

Dependencies: tokio (full), usage-rs (derive CLI parser), serde + serde_json, interprocess (cross-platform sockets), fd-lock (spawn lock), libc (process groups, mostly through `sys/`). Windows process groups use Job Objects.

**Memory bounds (§3.4 hardening)**:
- In-memory ring has a hard 64KB cap (`RING_CAPACITY`); full output goes only to `.output` on disk
- tee→fanout uses bounded mpsc (`CHUNK_CHANNEL_CAP=64`, approximately ≤512KB in flight), preventing slow watches from exhausting the process
- At most 512 disconnected sessions without work are kept in memory; finished tasks are capped as well as aged (500 per session, 2,000 in all); a child's last reply is kept up to 64 KiB
  <!-- deferred: removing directories no longer in memory when more than about 512 sessions disconnect during one scan of the session directories | impact: that sweep removes none of them; measured, sweeps work at 100 registrations a second and stall at 1,000 a second until the rate falls | trigger: a workload that registers hundreds of sessions a second -->
- Measured on one Linux machine with a release build (not guarantees): the earlier version's `status` fails from about 18,000 registered sessions, while this one answers with about 127 KB at any count; a start over 100,000 old session directories accepts a client after 0.2 s and has removed the backlog within about 20 s
- A request waits at most one batch of a sweep, and how long a batch takes depends on the storage: a session directory is renamed with the state lock held, because that rename and the check that the session has no connection and no work are one step. In the same cold start the slowest request took about 4 ms with the home on a memory filesystem, about 0.3 s on an NVMe disk, and 1.5 to 5.5 s on a rotational disk that was busy with the removal itself.
- Connection map / sessions grow and shrink with connections; terminal task entries remain for list/output until `finishedTaskRetention` (default 24h) removes them (not unbounded growth in the running tee)
- Zero active connections → kill tasks → remove socket/pid → exit (§3.2)

### 3.7 Mesh, Relay, and Post-Quantum Cryptography

- **Pure-Rust hybrid PQC transport (`X25519MLKEM768`)**:
  - Mesh peer-to-peer mTLS and default relay TLS 1.3 connections use `X25519MLKEM768` (`0x11ec`, `manager/src/intercom/mesh/pqc_kx.rs`), combining `ml-kem` (ML-KEM-768) with `rustls::crypto::ring::kx_group::X25519` without adding `aws-lc-rs` or CMake dependencies (`ring` itself still compiles its existing C primitives via `cc`). Relay `transport=proxy|dual` additionally accepts standard HTTPS WebSocket behind a TLS-terminating proxy and HTTP v2 (`/relay/v2/{open,rpc,stream,poll,ack}`); with `ohttp_gateway` enabled (forbidden on `rpk`), it also serves `GET /.well-known/ohttp-gateway` and `POST /ohttp` supporting both RFC 9458 (1 MiB) and Chunked OHTTP (5 MiB total, 16 KiB max sealed chunk). Clients using `--transport ohttp` support both Cloudflare topologies (`Client -> CF OHTTP Relay -> self-hosted /ohttp`, and `Client -> non-CF Relay -> CF OHTTP Gateway -> /relay/v2/*`; note CF Gateway rejects CF Relay traffic) with automatic Chunked-to-Poll fallback and later retries of streaming (`--ohttp-streaming auto|chunked|poll`). Every origin response and stream frame still proves `spki_pin` with Ed25519 signatures. Mesh direct links stay RPK-only.
  - `pqc_ring_provider()` orders `X25519MLKEM768` first, followed by `X25519`, `SECP256R1`, and `SECP384R1`, so classical peers automatically negotiate `X25519` fallback. The negotiated group is surfaced as `tls_kx`.
- **Hybrid PQC Relay E2EE (`X-Wing`)**:
  - Relay prekey announcements (`manager/src/intercom/prekey.rs`) and HPKE sealed envelopes (`manager/src/intercom/envelope.rs`, `ChaCha20Poly1305` + `HkdfSha256`) default to `X-Wing` (`SUITE_ID = SUITE_XWING = 0x0002`, 1216-byte public key, 1120-byte encapped key).
  - `SUITE_X25519` (`0x0001`, 32-byte public and encapped keys) remains supported for verifying legacy prekey declarations and decrypting legacy envelopes.
- **WebSocket Ping/Pong RTT probes**:
  - Both mesh peer links (`manager/src/intercom/mesh/transport.rs`) and relay links (`manager/src/intercom/relay_link.rs`, `manager/src/relay/client.rs`) send WebSocket `Ping` frames carrying an 8-byte big-endian `u64` sequence payload.
  - On real clocks, an initial probe runs 500 ms after connect and repeats every 10 s; matching `Pong` frames update `rtt_ms` next to the liveness ping of every 10 s, which ends a link after 20 s of silence (`PING_INTERVAL_MS = 10_000`, `PONG_WAIT_MS = 20_000`, so a dead idle link is found within about 30 s; only the one ping that checks a link after a wake waits 5 s). Any frame or byte from the peer starts that wait again, it does not run while our own writes may still be on the way, and a tick that comes over 1 s late is not counted as silence. Below about 50 KiB/s a 1 MiB frame needs both ends on this version: a peer of the previous version keeps its fixed write and pong timeouts and may still drop the link during the transfer.
- **2-phase Mesh Root Transfer**:
  - Live transfer (`pi-famulus mesh transfer-root <peer>`) runs over an authenticated mTLS peer link while holding an exclusive local `RootTransferGuard` (rejecting concurrent transfers and registry mutations with `TransferInProgress`):
    1. **Phase 1 (target promotion)**: The root sends `root_transfer` (`v: 1`, `root_pkcs8`, `registry`) and waits for `root_transfer_ack`. The target runs `install_transferred_root` (`manager/src/intercom/mesh/identity.rs`), which validates the root key and registry, writes the registry and refreshed membership credential, and publishes `mesh-root.pk8` last (rolling back on error) before reloading its live identity and replying `root_transfer_ack` (`v: 1`, `ok: true`).
    2. **Phase 2 (source demotion)**: Only after `root_transfer_ack` (`v: 1`, `ok: true`) arrives does the old root run `demote_root`, which issues a member credential for itself, writes `mesh-trust.json` first (preserving `root_spki` verification for `load_mesh`), and then removes `mesh-root.pk8` (plus `mesh-registry.json` and `mesh-issued.json`) before reloading its live identity.
    3. **Timeout / failure recovery**: Because target persistence completes before `root_transfer_ack` is received, an ACK timeout or source demotion failure can leave both nodes holding root; run `pi-famulus mesh status --json` on both nodes first to check `mesh.is_root` and `mesh.mesh_id`, and run `pi-famulus mesh demote-root --yes` on the old root if the target already holds root instead of retrying against another peer.

## 4. pi extension (TypeScript)

Directory: `extension/`; `package.json` declares `"pi": {"extensions": ["./src/index.ts"]}`.

### 4.0 One-shot mode

When pi reports the mode `print` or `json`, the extension does not use the daemon. The client is created disabled, so nothing connects, spawns a daemon or sends a request: no session is registered and no `owner.json`, event log, agent record or transcript is written. Bash runs locally in the foreground (a timeout or abort kills the command's process group on Unix). `task_start`, `monitor`, `task_list`, `task_output`, `task_stop`, `agent_message`, `SendMessage` and `ListSessions` are deactivated. A `subagent` call returns when every child has finished; the children run inside the pi process with in-memory sessions (`createPiSessionFn`), `resume` / `steer` / `extend` are errors, and no wake is sent. Hosted children are RPC-mode processes and are not one-shot.

### 4.1 manager client (`src/manager-client.ts`)

- `connect()`: §3.1 startup flow → hello(session_id=pi session id, pi_pid=process.pid)
- Multiplex requests/responses (id → Promise map); register event callbacks (`onEvent`)
- Disconnection: reconnect at once, then with exponential backoff from 100ms doubling to 2s, all within one 27s window (readiness and hello included), then re-hello, after which requests that are safe to repeat are resent (`agent_input` is not). A client whose session was taken over (`session_rebound`) stops reconnecting. Once registered, the extension writes `sessions/<sid>/owner.json`; **on complete failure bash falls back to pi's built-in local execution** (degrade, do not hang)
- `session_shutdown` → `shutdown_session` → close connection. Exception: `session_shutdown` with reason `reload` (`/reload`) parks the whole runtime (this connection, the subagent registry, monitors) on `globalThis`; the re-imported extension adopts it on its `session_start`, so the session's shells, monitors and subagents keep running. Registrations go through a recording stand-in for `ExtensionAPI` (`src/reload-handoff.ts`) and are replayed on the new pi. A runtime parked by a different extension version, or not adopted within 60s, gets the normal teardown

### 4.2 bash override (`src/bash-override.ts`)

Use `createBashToolDefinition(cwd)` for schema/renderer, implement execute ourselves:

```
schema: { command: string, timeout?: number(seconds, hard kill ceiling), run_in_background?: boolean }

execute:
  manager.start({kind:"shell", command, cwd, env: process.env + injected PI_*, timeout_ms})
  run_in_background → immediately return background notice
  otherwise wait(foregroundBudgetMs, default 20000, configurable):
    done → read full output → truncate tail (2000 lines / 50KB, same as built-in) → {content, details:{truncation, fullOutputPath}}
    budget expired → return one-line background status: `⏵ sh_x running in background · /tasks`
      (no instructions or duplicate output path in transcript)
      details: {backgrounded:true, task_id, fullOutputPath}; no-poll/end-turn guidance stays model-facing in tool guidelines
```

- `details` remains `BashToolDetails`-compatible (truncation/fullOutputPath); extension fields are added to details
- **Bare-sleep interception**: patterns such as `^\s*(sleep\s+\d|while true|until ...)` → error, suggest `monitor` or `run_in_background`
- **Bash inside child agents** (M3): register a variant forbidding auto-backgrounding (budget=0 semantics, timeout kills directly and reports an error)—lain's waitUntilExit lesson

### 4.3 task_* tools (`src/task-tools.ts`)

- `task_list({all?})` → manager list **merged** with hosted subagent children (extension registry + `sessions/<sid>/agents/*.json`); `pi-famulus ls` reads those persisted records too. Monitor rows add remaining timeout (`timeout in …` or `persistent`) and last output (`last output … ago` or `no output yet`) from the registry deadline / `lastOutputAt`; shell and subagent rows stay as they are. `lastOutputAt` updates on accepted `kind:line` records and raw newline-completed chunks even when that output is later deduped or rate-limited. `lastEventAt` stays the last delivered event (exit-caused-by-event unchanged).
- `task_output({task_id, cursor?, max_bytes?})` → manager output; return tail + file pointer
- `task_stop({task_id})` → manager stop

### 4.4 monitor tool (`src/monitor.ts`)

```
monitor({ command, description, timeout_ms? (min 1000, max 3600000),
          persistent? (default true when timeout_ms is absent; false = 300000 ms timeout), dedup_window_ms = 60000, fingerprint_mode = "exact",
          wake_on?, stall_after_ms? (min 10000, max 86400000) })
```

- `manager.start({kind:"monitor", run_in_background:true})` + `watch(task_id)`
- Rust preserves the raw output/cursor contract and adds optional logical-line records with versioned BLAKE3 fingerprints, bounded head/tail previews, original observation times and byte ranges. Complete-line hashes cover full bytes before preview truncation; non-newline progress emits unhashed incremental fragments after 250ms. The [metadata v1 contract](../manager/MONITOR_OUTPUT.md) specifies framing, strict opt-in ISO-edge normalization, EOF ordering, bounded history and safe raw replay/upgrade fallback.
- Extension-side notification handling:
  - `MonitorOutputBuffer`: default exact identity; optional `ignore-timestamps` selects Rust's ISO-edge fingerprint. Per-monitor maps retain at most 2048 identities. Pending repeats coalesce; actual delivery starts a fixed `dedup_window_ms` (0 disables; max 3600000). Repeats never extend the window, expiry alone sends nothing. Capacity eviction fails open. Legacy/raw fallback is not content-deduplicated and never hashes in TS.
  - `LineBatcher`: 200ms batching with bounded retained memory, per-line 500 and per-batch 3000 UTF-16-unit head/tail previews, truncation metadata. Rust line previews count Unicode scalars.
  - `RateLimiter`: token bucket (capacity 10, +1 every 2s) for raw event admission in normal mode. `OverloadController`: **primary** entry is drop-ratio — a full 30s window with ≥10 batches and ≥50% dropped. Under 200ms batching plus that bucket, sustained about 1 distinct batch/s (~1 line/s) or more enters summary within tens of seconds; about 2 distinct lines/s around 30s; below about 0.9 batches/s does not enter. A rolling 30s input average above 5 lines/s is **supplementary** only (draft value calibrated from one 2026-10-29 incident; accepted bytes/lines unavailable). INPUT is complete raw line records or newline-terminated chunks counted before the limiter (later-deduped lines still count; dedup does not consume tokens or the drop budget). Line-rate uses 30 completed seconds (`>` 5, so exactly 5/s at t=30s does not enter). Drop state is per-second buckets, hard-bounded, independent of batch count. Entry emits exactly one ENTER notice (threshold/drop reason; individual lines suppressed; first summary after 30s; raw via `task_output`) bypassing the token bucket. Interval stats begin at summary entry (the line-rate triggering batch is included; drop-ratio entry starts empty) and reset on each emitted summary. Summaries emit 30s after entry, then after another 60s, 120s, then every 300s (300s draft value); empty intervals send nothing and do not advance cadence; each summary is ≤1500 characters with since-previous lines/bytes/time/cursor, a `task_output` cursor-range hint, top-3 normalized signatures, `+N other signatures`, and new-since-previous. Both triggers below threshold for 60s exits summary: flush any nonempty pending interval (no cadence advance), then exactly one EXIT notice. Auto-stop is only the unverified safety backstop: ~1000 input lines/s sustained 60 completed seconds (draft value). Suppressed repeats do not consume tokens or count as overload drops. How the model should use overload summaries is follow-up; `extension/prompts/tools/monitor.md` is unchanged.
  - `wake_on` (RegExp source): the admission filter in front of all of the above. Non-matching line/progress records, and non-matching completed raw lines, stay in the task log and update `lastOutputAt`, but never reach `MonitorOutputBuffer`, `LineBatcher`, `RateLimiter` or the summary-mode line rate, and never set `lastEventAt`. They still feed the auto-stop backstop's separate line buckets (`recordFilteredLines`). A matching unterminated raw line is admitted at exit. Terminal and stall notices are not filtered.
  - `stall_after_ms`: one lazily re-checked timer per monitor. When no output (any record, or newline-bearing raw chunk) arrived for that long, one monitor event says so; the next output re-arms it. Silent after exit, timeout, protection stop or a model stop.
  - `NotifyCenter`: while busy, retains bounded head/tail content instead of overwriting with only the latest batch; output range/timing/count metadata merges, and one stable callback per pending monitor acknowledges delivery.
- Event injection: `<pi-famulus-wake kind="monitor">` (see §4.5); idle→triggerTurn; while busy, events are never steered: they coalesce per monitor and are sent after `agent_settled`, carrying `event-count` and `dropped-lines`
- Process exit, timeout, and rate-limit stop → terminal notices. timeout/exited/stopped notices share one fixed 10s non-resetting window (`MONITOR_TERMINAL_BATCH_MS`) into one `<pi-famulus-wake kind="monitor-terminal">` listing every invalidated monitor (`These monitors have stopped; nothing watches their sources now.`). A monitor's own pending output is flushed before its terminal notice; other monitors' pending output is left alone. Caused-by-event and model-stopped exits stay passive.
- No `timeout_ms` and `persistent` not `false` → persistent: lives until the command exits, `task_stop`, or session end (no timeout). `persistent:false` without `timeout_ms` → 300000 ms. `persistent:true` with `timeout_ms` is rejected.
- All time sources and timers use the `Clock` injected from extension scope, including batching, rate limiting, and timeout; tests use `ManualClock`, not global fake-timer replacement
- Prompt wording (misuse prevention): commands must be line-buffered; print explicit success and terminal failures, but routine unchanged retries may remain silent. Handling an event does not require a user-visible reply. On-demand `task_output` details/paging are allowed; polling to wait is not.
- Delivery acknowledgement starts a dedup window only for complete representative preview lines present in the actual delivered event, after both local and busy-agent truncation. Omitted/partially retained representatives fail open; they may appear on a later repeat rather than being silently suppressed. Pending metadata that exceeds the early-start buffer budget falls back to original bytes when they fit.
- Monitor wakes carry optional `output` metadata: original `firstObservedAt`/`lastObservedAt`, `cursorStart`/`cursorEnd` range envelope (may include interleaved events), `truncated`, `suppressedCount`, and `omittedChars`. Repeats are summarized with subsequent admitted output or terminal notices, not separate repeat-only wakes. `monitor.dedupe` is distinct from `monitor.drop`.
- Raw retrieval uses existing `task_output({task_id,cursor,max_bytes})` and bypasses all monitor transforms. The running-task poll guard records actual returned ranges, not only file size, permitting distinct pages while rejecting unchanged rereads. Reads default to a 64KiB tail and clamp at 1MiB before tail selection; prefer smaller detail ranges. Logs remain subject to existing retention and I/O failures.

### 4.5 NotifyCenter (`src/notify.ts`)

The sole injection outlet for all asynchronous events:

```ts
notify({ customType, content, details }): void
// idle    → pi.sendMessage(msg, {triggerTurn:true})
// busy    → pi.sendMessage(msg, {deliverAs:"steer"})   (not monitor events: they wait for agent_settled)
// passive → held until the agent settles, then pi.sendMessage(msg, {triggerTurn:false}): appended, no turn
```

- 200ms batching window: merge multiple task_exited events into **one** `<pi-famulus-wake kind="task">`, containing multiple `<task>` elements
- 10s fixed non-resetting window (`MONITOR_TERMINAL_BATCH_MS`): merge monitor timeout / exited / stopped notices into **one** `<pi-famulus-wake kind="monitor-terminal">` listing every id. The first notice starts the window; later terminal notices join it without resetting it. Nearby expiries share one wake for completeness. A busy agent is already turn-bound, so the window adds no extra delay before the next turn; an idle agent with a single exit may wake up to 10s later. `NotifyCenter.flush()` and session teardown release pending terminals immediately. Same-id notices in one window merge the richer status/detail/output/passive fields rather than dropping the second. After a monitor id is delivered, a late duplicate (manager/reconcile) does not open another window for the NotifyCenter lifetime. Pending terminals are not dropped on dispose: live teardown (new/resume/fork/quit) flushes them to the old live session; file teardown (handoff-ended/session-mismatch) appends that window's held monitor output (if any) then the formatted terminal wake to the old SessionManager file, not the new pi. This does not shorten pi steer latency.
- Deduplication: send the same event for the same task only once
- Busy delivery queues a steer in the host. `triggerTurn:true` also queues while the host is streaming; it cannot interrupt or recover a hung stream. NotifyCenter does not infer a hang from elapsed busy time or resend queued wakes. Genuine hung-stream recovery belongs to the host.
- All asynchronous injections share one `customType`: `pi-famulus-wake`. The former per-kind notification types are no longer emitted or registered. Their renderers were removed; older transcripts use pi's default custom-message rendering.
- The lead-in is just one sentence, exported as `FAMULUS_WAKE_LEAD_IN`:

```ts
export const FAMULUS_WAKE_LEAD_IN =
  "System wake — not a new user message. Handle this <pi-famulus-wake> before other work.";
```

  content = lead-in + blank line + one `<pi-famulus-wake>`. Replacing the lead-in with `""` still leaves a parseable envelope. The renderer reads only `details.kind`, not a type guessed from XML. Pill color/glyph comes from status/exitCode in details, not summary text.

### pi-famulus-wake contract (authoritative for the eval wake adapter)

Attributes use kebab-case, values are XML-escaped. All child-element text is escaped (including monitor `<event>`). `details` uses camelCase, discriminated by `kind`. `still-running` is a child element, not an attribute; omit if empty. Item text is the display title (shell: command collapsed to one line and capped at 80; agent: name).

| kind | Root attributes | Child elements | details |
|---|---|---|---|
| `task` | (none; still-running is not an attribute) | Optional `<still-running><item id>`; one or more `<task id kind status duration-ms exit-code? signal?>`, containing `summary` `command` `output-file` `preview` | `{ kind:"task"; stillRunning: {id,title}[]; tasks: [{ id, taskKind, status, summary, command, outputPath, preview, durationMs, exitCode: number\|null, signal?: string }] }` |
| `monitor` | `id` `description` `status?` `event-count?` (when >1) `dropped-lines?` (when >0) | `<event>`; optional `<output first-observed-at? last-observed-at? cursor-start? cursor-end? truncated? duplicates-suppressed? omitted-chars?>` with raw retrieval hint | `{ kind:"monitor"; id; description; status?; event; eventCount?; droppedLines?; output?: MonitorOutputInfo }` |
| `subagent-handover` | `run-id` `child-id` `name` `status` `status-as-of?` | Optional `<still-running>`; `summary`; optional `changed-since-as-of`; `prompt` `result`; optional `error`, `warning` | `{ kind:"subagent-handover"; runId; childId; name; status; statusAsOf?; stillRunning: {id,title}[]; summary; prompt; result; error?; warning? }` |
| `subagent-done` | `run-id` `status` `duration-ms` `status-now?` | `summary`; optional `changed-since-as-of`; then one `<child id name status status-as-of?>` per child, containing `prompt` (head capped at 2000), optional `error`, optional `warning`, `result` (tail capped at 2000) | `{ kind:"subagent-done"; runId; status; runStatusNow?; durationMs; summary; children: [{ childId, name, status, statusAsOf?, prompt, result, error?, warning? }] }` |
| `supervisor-request` | `from` `name` | `message`, `reply-with` | `{ kind:"supervisor-request"; from; name; message }` |
| `supervisor-update` | `from` `name` | `message` | `{ kind:"supervisor-update"; from; name; message }` |
| `monitor-session-end` | `reason` | `summary`; one `<monitor id description elapsed-ms>` per stopped monitor (original-output pointer; log retained 24h) | `{ kind:"monitor-session-end"; reason: "new"\|"resumed"\|"forked"\|"handoff-ended"\|"session-mismatch"; ids: string[]; monitors: [{ id, description, elapsedMs, outputPath }] }` |
| `monitor-terminal` | (none) | `summary`; one `<monitor id description status dropped-lines?>` per invalidated monitor, reusing the monitor `<output>` metadata element when present | `{ kind:"monitor-terminal"; ids: string[]; summary: string; monitors: [{ id, description, status: "timeout"\|"exited"\|"stopped", detail, droppedLines?, output? }] }` |
| `subagent-overrun` | `run-id` `child-id` `name` `elapsed-ms` `budget-ms` `reminder` `hard-ceiling-ms?` (time left to an opt-in `hardTimeoutMs`) | `summary`; `last-activity` (attr `ago-ms`); optional `<shell task-id elapsed-ms output-bytes? output-idle-ms? growing?>` containing `command` (head, one line) and `output-file`; `options` (the three actions and the no-action outcome); optional `<also-overdue>` with one `<child run-id child-id name elapsed-ms budget-ms reminder next-reminder-ms hard-ceiling-ms?>` per other overdue child, each containing its own `last-activity` and optional `shell` | `{ kind:"subagent-overrun"; runId; childId; name; elapsedMs; budgetMs; reminder; nextReminderMs; hardCeilingMs?; summary; lastActivity: { agoMs; text }; shell?: { taskId; command; elapsedMs; outputPath; outputBytes: number\|null; outputIdleMs: number\|null; growing: boolean\|null }; additional?: [{ runId; childId; name; elapsedMs; budgetMs; reminder; nextReminderMs; hardCeilingMs?; lastActivity: { agoMs; text }; shell? }] }` |

- Every kind ends its root attributes with `as-of` (UTC ISO-8601 to the second, e.g. `as-of="2026-10-05T12:27:26Z"`): when the wake was generated, i.e. when the NotifyCenter received it or built it (task batches, coalesced monitor events). A passive notice held until the agent settles keeps its build time. `details.asOf` is the same instant in epoch ms. Stamped by the NotifyCenter, not by the formatters, so every wake gets it from one place.
- When a steered or turn-triggering wake enters the model's context (pi `message_end`, see `wake.inject`), the extension replaces it with a re-rendering from `details` that adds `age-ms` after `as-of` (how old the snapshot is at that moment; `details.ageMs`). The replacement is what pi persists. Content that is not the canonical rendering of its `details` is left alone. Passive wakes are appended when sent and get no `age-ms`.
- **Status re-check at injection** (`subagent-handover`, `subagent-done`). A subagent wake is a snapshot taken at `as-of`; by the time it reaches the model the parent may already have resumed a child it lists as ended (2026-10-05: 6 of the 66 handover/done wakes appended while the copied events.jsonl still covered them, 12 child entries, counted against the agent.start/agent.settle timeline). At injection each child's status is read from the registry. Policy: **mark, do not supersede**. A changed child shows its current `status` and keeps the snapshot's as `status-as-of` (`statusAsOf`); its `prompt`/`result`/`error` stay those of the snapshot. `subagent-done` gains `status-now` (the run's current status, when it differs) and both kinds gain one `<changed-since-as-of>` line naming each change; when a child is pending or running again it also says what will arrive (`subagent-done`: "another subagent-done arrives when it finishes"; `subagent-handover`: "its result arrives as a new wake"). Superseding (dropping the stale wake) was rejected: the snapshot's results of children that did finish are still the parent's only copy in context. Unchanged wakes only gain `age-ms`.
  - deferred | re-checking `<still-running>` lists, `subagent-overrun` and `task` wakes, and a child that settled again with the same status after `as-of` | impact | a stale still-running list or overrun reminder can still reach the model as if current (it now carries `as-of`/`age-ms`) | trigger | a transcript where the parent acts on such a stale item
- Omit the `exit-code` attribute when `exitCode === null`; details always uses `number | null`. `signal` is a signal-name string (`"SIGTERM"` | `"SIGKILL"`), omitted if absent, not a number.
- `reply-with` text is `agent_message { action: "reply", to: "<childId>", message: "<your decision>" }`, not included in `message`.
- The subagent-done pill shows per-status counts, e.g. `3 completed · 1 failed`.
- Parent behavior guidelines use a named `pi-famulus` section, not an entire forced system prompt. `before_agent_start` initializes user turns; `context_with_system` restores only that section in each model request if pi's base-prompt rebuild removed it. Wake turns skip `before_agent_start`, and tool-result continuations can remove run-local sections. The repair neither rewrites the persisted transcript nor replaces other system content/sections. Ordinary `session_start` contexts do not provide the command-only `getSystemPromptOptions` method.
- Handle `<pi-famulus-wake>` before continuing. After starting/re-arming a monitor or handling its event, complete immediate work, then end the turn with no tool call; wait for the next notification. Unchanged/intermediate events can be handled without a user-visible reply; read original details on demand, never as a waiting loop. Do not poll, sleep, fabricate a state, or call a UI extension's `wait_for` to yield. Legitimate UI-condition waits remain available. Instruction visibility is deterministic; model compliance is measured separately by opt-in compatibility evals.

### 4.6 subagent tool (M3)

Modules: `src/subagent/` (types.ts / runner.ts / registry.ts / pool.ts / tool.ts / child-bash.ts / hosted-session.ts / fleet-widget.ts) and `src/child-mode.ts`.

Each subagent is a daemon-owned `pi --mode rpc` process (`pi-famulus __rpc`), not an in-process `createAgentSession` (one-shot sessions excepted, §4.0). The extension runner (`InProcessRunner` over `createHostedSessionFn`) still owns budgets, stalls, wakes, and the permit. The daemon tracks residency from `agent_start`, `agent_settled`, and process exit, plus the retention timer, and relays JSONL. The production session factory is `createHostedSessionFn`. Tests inject a fake `CreateSessionFn`. If the daemon or pi is missing, that subagent call fails; bash, monitor, and `task_*` keep working. There is no in-process fallback: in-process children exist only in one-shot sessions.

**Child-session construction**: the daemon spawns pi with the parent's resource flags and a file-backed session in `<home>/agents/sessions/` (`--session-dir` with `--session-id` for a new conversation), so it is not listed among pi's own sessions. Model resolution uses `ctx.modelRegistry.find(provider, id)` / `getAvailable()`; default model = parent session's current model (`ctx.model`). A parked child respawns on the next prompt, steer, or follow-up, reusing the session file. The spawn environment (provider credentials included) is stored with the daemon's control record so a daemon restart can respawn it. "Resume" is another `prompt`, composed as described below. Takeover aborts the process and waits until it exits before interactive pi opens the file.

**Starting and sending to a child**: `agent_spawn` and `agent_input` say in `conversation` what the text assumes of the child's conversation.

| `conversation` | Meaning | When a process must be started | When one is running |
|---|---|---|---|
| `required` | Goes on from the existing conversation | Opens the file with content; without one, `E_NO_SESSION` and nothing is started | Accepted only if the process has a conversation, else `E_NO_SESSION` |
| `fresh` | The text carries the whole task | There must be provably no conversation (no file, or an empty one), else `E_SESSION_EXISTS` | Same |
| omitted | An older extension | The daemon looks for the file by the record and the known directories, and starts a new one if there is none | Accepted |

A process has a conversation when it was started on a file with content, or pi has accepted an input from it or run a turn; while its first input is unanswered, both values are refused. Only operations that add to the conversation are held to the field: `abort`, `clear_queue` and reads are not. A start is also refused with `E_FORBIDDEN` while a user's pi has the child or one of the files it would write, or when the child belongs to another run, and with `E_BAD_REQUEST` when a request with the field names two different existing conversations. The file is taken from the control record, then `session_file`, then the command's `--session`, each also looked for under the same name in `agents/sessions/`. An older daemon ignores the field.

A child has one process at a time: before starting a new one the daemon waits for the previous one to exit, ends its process group after 5 s, and refuses the start if it still does not exit. A parked process that has not exited 30 s after its stdin closed is ended too. If the daemon no longer knows a child (its control record was reclaimed), the extension starts it again and resends. The extension waits 60 s for `agent_spawn` and `agent_input`: the daemon may need up to 40 s to end a previous process, start a new one and deliver.

<!-- deferred: waiting after a daemon crash for an old child process before starting that child again; its wrapper ends it within about 2 s | impact: a daemon started inside that window can start the child a second time, two processes on one conversation | trigger: a report of two processes of one child after a crash -->

What the extension sends on a resume depends on what there is: a child with a conversation gets the message alone (`required`); one that never had a conversation gets its task again with the message (`fresh`), and is refused if the whole task is no longer available; one whose conversation is gone is refused and not started, unless its process is still running and holds it, which gets the message alone; and if a place where the file could be cannot be read, that is "cannot tell", and the child is not started.

<!-- deferred: a process that took an input, never answered and wrote no file still counts as a conversation to the daemon | impact: a resume is refused with E_SESSION_EXISTS until that process is parked | trigger: a report of a child that cannot be resumed until it parks -->

**Tool schema** (typebox, field-name contract):

```
subagent({
  tasks?: [{ agent?: string, prompt: string, name?: string }],   // parallel, 1..10
  chain?: [{ agent?: string, prompt: string, label?: string }],  // sequential, forced synchronous execution
  async?: boolean,            // true=return run_id immediately
  concurrency?: number,       // 1..8, default 4
  fail_fast?: boolean,        // default false; stop only unstarted tasks, let started tasks finish
  model?: string,             // fuzzy model spec, see "Model resolution" below; optional ":<thinking>" suffix
  timeout_ms?: number,        // soft time budget per child turn, default 1800000, 1000..3600000; also the budget for resume and extend
  action?: "list"|"get"|"status"|"interrupt"|"resume"|"steer"|"extend"|"models",   // manage existing runs
  run_id?: string,            // action target
  child_id?: string,          // steer/interrupt/resume may target a single child
  message?: string,           // steer/resume content
})
```

- `tasks` and `chain` are mutually exclusive, and both exclude `action`; exactly one of the three is required
- Synchronous path: wait until all finish or **subagentBudgetMs (default 45000, configurable)** expires → switch to asynchronous execution, immediately return `{ run_id, status: "backgrounded" }` + "You will be notified on completion; do not poll" wording; on completion NotifyCenter injects `<pi-famulus-wake kind="subagent-done">`
- Chain interpolation: `{previous}` = previous node's result text; `{outputs.<label>}` = result from the named node; undefined label reference → immediate error, start nothing
- Parallel: worker pool (concurrency slots), results returned in tasks-array ordinal order
- One child failure does not bring down the group: mark that result entry `status:"failed", error`; fail_fast=true cancels unstarted entries
- Result text: each child's `session.getLastAssistantText()`; empty → "(no output)"
- Depth: extension records its own depth (main=0); child-session tools **exclude subagent** (hard depth-1 cap, no deeper nesting in v1). pi-famulus does not initialize inside a child, so children also get no `monitor` or `task_*` tools; their bash is the foreground-only replacement
- **Child configuration and isolation** (pi ≥1.0.0): each child uses a file-backed SettingsManager and ordinary resource discovery, preserving global/project paths and the parent’s project trust decision. Named built-in factories provide codemode, tool-search, and MCP while respecting user enable/disable settings; `bindExtensions()` runs startup/resource-discovery hooks. A session-local event-bus probe makes famulus return before parent initialization. SDK custom tools add communication and replace enabled bash without background support; children receive `CHILD_BEHAVIOR_GUIDELINES`. Omitted agent tools inherit `defaultTools`; explicit lists, including `[]`, restrict access plus communication. Explicit non-MCP allowlists exclude MCP tools across supported SDK versions. Disposal awaits child shutdown hooks and MCP cleanup, including sessions still being created. Parent-only CLI resource overrides are not copied. CI checks pi 1.0.0 and latest.
- **Unified clock and generation timer ownership**: the extension creates one `Clock` and injects it into time-dependent services. `ManualClock` deterministically runs timers by deadline, then insertion order for ties; already-due timers created during `advance()` also run, clearing a timer inside a callback prevents later execution, and intervals crossed by a large advance fire once per due point. Each child generation owns a `TimerScope`; settle, interrupt, resume, or dispose clears all timeouts in that scope, preventing expired generations from affecting later state. No Effect-TS required; the rejected pilot's rationale and measurements are in `docs/decisions/effect-child-runner-pilot.md`.
- Child bash: `child-bash.ts` forbids backgrounding—schema has no `run_in_background`; execute uses manager start + wait (full timeout_ms), SIGKILLs on expiry and returns a timeout error (never backgrounds); bare-sleep interception matches main bash. The commands do not receive `PI_FAMULUS_CHILD_ID` or `PI_FAMULUS_CHILD_TOKEN`, and neither does a daemon the child has to start, so a `pi` started from a child's shell is an ordinary `pi` (in print or JSON mode it does not use the daemon)
- Limits: no subagent count cap (startup ramp of 5 then ~600ms stagger). Stall watchdog—no child events for `stallMs` (default 5min) → abort and automatically continue on the **same session** (continuation prompt, transcript preserved), up to `stallRetries` (default 1), only then mark `failed (stalled)`. Shell CPU is queued/reniced by daemon `maxLoad` (see `docs/global-capacity.md`).
- Management actions: `list` (all runs + state in this session), `get` (run_id → full results), `status` (run_id → each child's state/elapsed time/last event), `interrupt` (abort a child or entire run), `steer` (running child → `session.steer(message)`), `extend` (running child → new soft deadline `now + timeout_ms`, default the child's spawn budget), `resume` (ended child → continue with a `prompt` composed as above, new turn with budget `timeout_ms` or the spawn budget, notify again on completion; returns at once, and says when the child is queued for an admission slot), **`models` (list selectable models for a pre-call check)**

**Runs in memory and after a restart**: at most 64 complete runs whose result the parent has stay in the registry; the oldest beyond that leave, their hosted processes left to the daemon. `get` and `status` of such a run are answered from the agent records without starting anything, and `resume` / `steer` / `agent_message send` take a child up again. Those three look a child up in the current session's records only, and recover one that has no handle in this process. At session start (not on `/reload`) `subagent/adopt.ts` takes over, run by run, the records still marked running or owing a notice:

| The daemon's answer | Result |
|---|---|
| still running | subscribe to its events, ask once more, then wait for it to end |
| finished | the status and last text the daemon recorded. The status follows the stop reason of the turn's last assistant message: `error` is `failed`, `aborted` is `aborted` (the child is `interrupted`), any other is `completed`. A turn with no assistant message is `unknown`: the child is `interrupted` |
| unknown child | `interrupted` |
| cannot be asked | the run is neither written nor reported; tried again after 1 s, 5 s, 30 s and on every reconnect |

A run gets one `subagent-done` once none of its children is running. Each child's record, looked up among its own session's records only, says `wake_due: true` before the notice is sent, and the flag is cleared once the notice is in the session. A send that fails is retried every second, 5 times; after that `wake_due` stays and the next session start sends the notice again.

**Child lifecycle (state machine)** (runner.ts; decision record: `docs/decisions/subagent-soft-deadline.md`)

`ChildStatus` stays `pending | running | completed | failed | interrupted`. Overrun and stall-restart are conditions of a `running` child, not statuses: the registry, fleet widget, agent records, `/tasks` glyphs and the manager's record reader all switch on the five statuses, and a child past its budget is still running.

Per user turn (launch, or a `resume`), the runner keeps:

- `turnBudgetMs`: the turn's soft budget, `timeout_ms` at spawn, or the `timeout_ms` passed to `resume` (default: the spawn budget). The overrun wake still reports this as `budgetMs` / `budget-ms`. Distinct from config `subagent.budgetMs` (the 45s synchronous-wait budget).
- `turnBudgetStart`: set once admission and session creation finish (queue time is not budget). Stall retries do not reset it.
- `softDeadlineAt = turnBudgetStart + turnBudgetMs`; `extend` moves it to `now + timeout_ms`.
- `reminders` (count) and `nextReminderAt`: the overrun reminder schedule.
- `hardDeadlineAt = turnBudgetStart + hardTimeoutMs`, only when `hardTimeoutMs > 0` (config, default off). Nothing the model can call moves it.

All of these are turn-level fields. Each generation (first prompt, stall retry, resume) re-arms its timers from them inside its own `TimerScope`; nothing is re-derived from the generation start.

| Event (source) | From | To | Effect |
|---|---|---|---|
| `startChild` (tool: tasks/chain) | — | pending | Waits for an admission slot. No timers. |
| Admission granted + session created | pending | running | `turnBudgetStart = now`; arm soft deadline, hard ceiling (if set), stall watchdog; prompt. |
| Admission denied (fail_fast) / session create fails | pending | interrupted / failed | settle |
| Session event (`message_update`, …) | running | running | Re-arm stall watchdog (paused during tool execution and pending `need_decision`). |
| Prompt resolves, no failure | running | completed | settle |
| Prompt rejects / model failure | running | failed | settle |
| Stall detected, retries left | running | running (restarting) | Abort the generation; retry on the same session after `stallRetryDelayMs`. The turn's soft-deadline and hard-ceiling timers stay armed through the delay. `steer`/`followUp` reject until the retry starts. |
| Stall detected, no retries left / abort never finishes | running | failed (`stalled`) | settle |
| Stall retry begins | running (restarting) | running | New generation scope; re-arm the soft timer at `nextReminderAt` (or `softDeadlineAt` before the first reminder) and the hard ceiling for its remaining time. Budget and reminder count are not reset. |
| **Soft deadline / reminder tick** (timer) | running (incl. restarting) | running | **No abort, no shell stop.** `reminders += 1`; `onOverrun` → `<pi-famulus-wake kind="subagent-overrun">` to the parent + `agent.overrun` event; `nextReminderAt = now + overrunRepeatMs`. |
| `extend` (tool, parent) | running | running | `softDeadlineAt = nextReminderAt = now + timeout_ms` (default: the spawn budget). Reminder count kept (numbering continues). Does not move the hard ceiling; the result says so when one is set. Not running → error. |
| `steer` / `followUp` (tool `steer`, `agent_message` send/queue/broadcast) | running | running | Delivered as before. If a reminder already fired this turn and the (possibly extended) soft deadline has passed, postpone the next one to `now + overrunRepeatMs`. Before the first reminder, or while `now < softDeadlineAt` after an `extend`: no timer change. A delivery that resolves after its turn settled, or after a later generation started, changes nothing. |
| `need_decision` pending (`contact_supervisor`) | running | running | Stall watchdog paused. Overrun reminders are **held**: one that comes due is not sent (the parent already has a `supervisor-request` wake for this child). The soft budget keeps counting and is not reset. When the decision resolves (reply, decision timeout, or teardown), a held reminder is sent at once and the schedule continues from it. The hard ceiling is not held. |
| Hard ceiling (`hardTimeoutMs > 0`, timer) | running (incl. restarting) | interrupted (`timeout`) | Today's behaviour: settle, then abort the session, which aborts the running tool and stops the child's foreground shell (`task.stop reason=tool`). Also checked when a generation (re)starts: already past → settle without prompting. |
| `interrupt` (tool, `/tasks`) | pending / running | interrupted | settle, then abort |
| `dispose` (run teardown, session shutdown) | any | interrupted (`disposed`) | Clear timers, dispose the session. |
| `resume(message, timeout_ms?)` (tool): **requested** | completed / failed / interrupted | pending (**queued**) | Checked at once (not disposed, has a session, and the child can be given the message: see "Starting and sending to a child"); the tool call returns here and never waits for a slot. New user turn: `turnBudgetMs = timeout_ms ?? spawn budget`, `reminders = 0`, stall budget reset, a fresh result promise. The registry shows the child `pending` with the previous turn's result cleared. No timers. |
| Abort drain, then admission (background) | pending (queued) | running | Waits for a still-unwinding abort (bounded by `stallMs`), then for an admission slot (FIFO behind every other waiter, first launches included). Granted: same as "Admission granted" above (`turnBudgetStart = now`, timers armed, prompt). |
| Abort drain does not finish within `stallMs` | pending (queued) | failed | settle (`session did not go idle after the abort; cannot resume`). The parent learns it from the settle wake, not from the tool call. |
| `interrupt` / `dispose` while queued | pending (queued) | interrupted | settle. When the slot later reaches that turn's request, admission sees (through the request's generation ticket, not the handle's current status) that its generation settled and hands the slot on at once, even if a newer resume of the same child is queued meanwhile; the child never shows `running` for it. |

Invariants:

- **settle** (every terminal transition) clears every timer of the generation scope: soft deadline, reminder, hard ceiling, stall watchdog, retry delay. Timer callbacks also check `settled || disposed || gen !== generation`, so no overrun wake fires after settle.
- The overrun and hard-ceiling timers deliberately do not use `isCurrent()`: during a stall's retry delay the child is still running from the parent's view, so a reminder is still due, and a spent hard ceiling must still settle.
- Without `hardTimeoutMs`, nothing in this table aborts a child for running long. Only the stall watchdog (no session events, outside tool execution), `interrupt` and `dispose` abort it.
- Admission gates generations, never tool calls. Before this, `resume` awaited the slot inside the parent's tool call: with every slot busy the parent sat in one tool call for up to 1375 s and handled no wake, steer or message meanwhile (chief session of 2026-10-05).
- **One wake per settle.** Each settle of a backgrounded or resumed child produces exactly one wake: `subagent-handover` while another child of the run is pending or running, otherwise `subagent-done`. The run-level `subagent-done` is never sent while a child of the run is pending or running; a first-launch run whose last first-generation result arrives while a resumed sibling still runs sends nothing, and that sibling's settle sends the `subagent-done`.

**Model resolution** (pi multi-provider verified: `modelRegistry.getAvailable()` / `find(provider,id)`; whitelist = settings `enabledModels` / `--models` → `ctx.scopedModels`):

- Candidate set: nonempty `ctx.scopedModels` → scoped only (respect user whitelist); otherwise `modelRegistry.getAvailable()`
- Matching algorithm (pure function `resolveModelSpec(spec, candidates)`): ① exact (`provider/id` or a unique bare-id match) → ② case-insensitive id/display-name substring; 0 matches → no-match result retaining the full candidate list; multiple matches → error listing matches, suggesting a `provider/` prefix to disambiguate
- No-match rendering (`modelResolutionError`) suggests corrections without resolving them. Rank case-insensitive exact ids, id-prefix completions, then contained-id families ahead of typos within Levenshtein distance `min(2, floor(requestedId.length / 3))`. Within a closeness rank, prefer the requested provider, then full-label edit distance and lexical order. Thus `openai/gpt-5.6` suggests its family variants, not nearby version numbers; this does not change resolver substring semantics. Suggest three labels by default, including equally close ties up to a hard cap of five; report dropped ties as `… and N more equally close`. When nothing is close, report the selectable-model count and `subagent({action:"models"})` instead of dumping the catalog.
- Provider diagnostics describe only the selectable candidate set: an absent provider is "not available in this session"; a provider known only as an id namespace "has no selectable models in this session". If the requested id exists exactly under other providers, explicitly name those selectable labels instead of generic suggestions, even when the requested provider has models. The same five-label cap and omitted-tie count apply.
- Specs can carry a `:<thinking>` suffix (e.g. `claude-haiku-4-5:high`), overriding the agent definition's thinking after parsing. Valid levels mirror pi core's `VALID_THINKING_LEVELS` (`off, minimal, low, medium, high, xhigh, max`; the SDK does not export the list, so `src/thinking-levels.ts` keeps the parity-pinned copy, re-exported by `model-spec.ts`)
- Unknown `:<suffix>` handling mirrors pi's `parseModelPattern(allowInvalidThinkingLevelFallback)`: on a full-spec **no-match** with an unrecognized suffix, the resolver retries without the suffix; a resolvable base adapts with a **warning** on the child result (never silent), while a still-unresolvable base fails hard with the invalid suffix named in the error. A full-spec **ambiguity never retries** — ambiguity is semantic, not syntax. Literal ids whose trailing `:segment` is not a valid level (OpenRouter `:exacto`) win because the full spec matches them before the retry fires; conversely, an id literally ending in a valid level (`:high`) is read as a thinking override, never as a literal id. A `provider:id` separator is never a thinking suffix: known-provider / first-colon detection (case-insensitive; a known provider is a candidate's `provider` field or the first `/` segment of its id, so a scoped OpenRouter whitelist of `openai/...` still protects `openai:`) runs **before** valid-level splitting, so `openai:off` / `openai:max` / `openai:nonexistent` stay hard no-matches instead of fuzzy-matching an unrelated id. Bare `id:thinking` (`gpt-5.2:off`) and `provider:id:thinking` (`openai:gpt-5.2:off`) still resolve.
- Tool parameter `model` resolution failure → **hard error** (actionable diagnostics, LLM can retry); agent-definition file `model` resolution failure → **fall back to parent model** + warning in result details (user-authored files can become invalid across machines; do not fail hard)
- Unspecified: child inherits parent's current model (`ctx.model`)
- `action:"models"` returns one candidate per line, `provider/id — display name`, marking the parent model `(current)` and whitelist source `(scoped)`

**Notification format** (NotifyCenter batching follows task_exited rules):

Completion uses `<pi-famulus-wake kind="subagent-done">`, handover uses `<pi-famulus-wake kind="subagent-handover">`. Shapes are in §4.5; do not use `<subagent-notification>`.

**Fleet widget** (part of M5 brought forward to M3 because it depends on the registry): `ui.setWidget("pi-famulus-fleet", lines, {placement:"belowEditor"})`, only when `ctx.hasUI`; content = one summary line of live work, e.g. `● 2 shells · 1 monitor · alpha 12s · beta 8s   /tasks`, cleared with `undefined` when none are active; updates on every registry state transition + a 5s elapsed-time refresh (while active).

### 4.7 comms (M4)

Modules: `src/comms/` (mailbox.ts / tools.ts / routing.ts). **Depend only on the `CommsHost` interface in Appendix B**, never import the subagent implementation (tests use a mock host).

- `contact_supervisor` (registered in child sessions, customTools): `{ reason: "need_decision"|"progress_update", message: string }`
  - `progress_update`: send and return immediately (notify parent through NotifyCenter's `<pi-famulus-wake kind="supervisor-update">`, nonblocking)
  - `need_decision`: block child tool execute until the parent replies; **independent per-child waiter** (no global lock—pi-intercom lesson); 10min timeout returns `"Supervisor did not respond within 10 minutes; decide yourself and continue."`; parent receives `<pi-famulus-wake kind="supervisor-request">` (see §4.5) and answers with `agent_message reply`
- `agent_message` (parent session; child variant carries `from`): `{ action: "send"|"reply"|"broadcast"|"list", to?: string(child_id|name), message?: string, delivery?: "steer"|"queue"(default steer) }`
  - Send to running child: steer → `prompt` with `streamingBehavior: "steer"`; queue → `prompt` with `followUp`
  - Send to an idle or finished child starts a new turn (`prompt`), as `resume` does, and fails where a resume would (its conversation is gone, a user's pi has it). The tool text says whether that turn started or is waiting for a machine slot. `subagent({ action: "resume" })` is the same path and still notifies on completion
  - Reply: resolve the child's pending need_decision waiter; no pending request → error listing waiting children
  - Broadcast: steer all active children in the same run
  - List: all children in this session + status + pending requests
- Sibling messages: child-session agent_message carries `from: childId`; routing verifies that source and target share the **same run_id** (lineage check), rejecting cross-run messages with an error
- All communication enters a mailbox log (in-memory ring, 200 entries/run); `list` shows the latest 20

### 4.8 Agent definitions (M5)

Modules: `src/agents/` (definition.ts / loader.ts / builtins.ts). **Pure modules, zero pi dependencies**; index.ts wiring happens during integration.

Markdown files, frontmatter (hand-parsed YAML subset, no dependency):

```markdown
---
name: explorer
description: Fast codebase exploration — finds files, symbols, answers structure questions
tools: [read, bash, grep, find, ls]     # optional allowlist; omit to inherit user defaultTools
model: anthropic:claude-haiku-4-5       # optional; "provider:id" or bare id
thinking: high                          # optional: off|minimal|low|medium|high|xhigh|max (src/thinking-levels.ts)
---

You are an explorer agent. ... (body = appended system prompt segment)
```

- Three override tiers (later wins): builtin → `~/.pi/agent/agents/**/*.md` → `<cwd>/.pi/agents/**/*.md`; same-name definitions override, `description` required, `name` must match `^[a-z][a-z0-9-]*$`
- At least two builtins: `explorer` (explicit read-only tool allowlist), `worker` (inherits user default tools)
- Loading: session_start + lazy reload before each subagent call (mtime cache; skip files that fail parsing and report them in status)
- Unknown name: `subagent({agent:"xxx"})` errors, listing available agent names

### 4.9 Configuration

`~/.pi/agent/pi-famulus/config.json` is read by both sides: the extension reads `foregroundBudgetMs`, `managerPath` and the `subagent` object; the daemon reads `goneSessionRetention`, `emptySessionRetention`, `finishedTaskRetention`, `parkedAgentRetention`, `subagentSessionRetention`, `maxLoad` and `maxWarmAgents`; the extension also reads `finishedAgentRetention`. Keys, defaults and meanings: `docs/configuration.md`.

## 5. Testing strategy

### Rust (`manager/tests/`, black-box integration)

No dependency on crate-internal APIs: spawn the compiled binary and send frames directly with std UnixStream/TcpStream:

- Protocol: round-trips for every hello/start/wait/output/stop/list/watch message
- Events: task_exited push, output push after watch
- Lifecycle: zero connections → manager exits and tasks are cleaned up; lifetime-lock singleton (`manager.lock`; a second daemon refuses to start)
- Crash: kill -9 / panic manager → all task process groups are cleaned up with it (SIGTERM; SIGTERM-ignoring members receive SIGKILL only after the 2s grace; stubborn-group cleanup takes about 2s + process-kill time) → after restart, still-running records become orphaned (manager-crash), no adoption, no signals
- Output: incremental cursor reads of large output, UTF-8 lossy decoding

### TS (`extension/tests/`)

- Pure functions: LineBatcher (batching/caps), RateLimiter, notification formatting, result truncation
- Bash override: mock manager client (in-memory protocol implementation) checks budget-triggered backgrounding and fallback paths
- NotifyCenter: batching/deduplication/idle-busy routing

### End-to-end

Manual after M1: run long commands with `pi -e ./extension`, verify automatic backgrounding + notifications + `pi-famulus list`.

## 6. Non-goals (explicitly excluded in v1)

- A second pi process opening a hosted session file at the same time (pi does not lock session files; attach goes through the daemon)
- Worktree isolation, workflow-script sandbox, a watchdog for a detached runner (the extension stall watchdog of §4.6 still runs against the hosted session), missions
- Compatibility with pi-subagents / pi-intercom
- In-place `exec` upgrade on Windows (Unix-only; Windows replaces the binary and restarts). Windows itself is supported: named-pipe IPC and a Job Object lifeline (`KILL_ON_JOB_CLOSE`, manager/src/sys/windows.rs:6)

## Appendix A: TS pure-function signature contract (shared basis for implementation and tests)

**Ruling notes (2026-09-17, added after contract-test disagreements; revised the same day after implementation-side convergence)**:

- `maxLineChars` / `maxBatchChars` are **hard retained-text caps with bounded head/tail previews**. Truncation is reported through `onFlush` metadata; omission markers consume the retained-text budget. A bounded preview is not evidence that every original line was displayed.
- LineBatcher's timed flush **drains the entire buffer, including an unterminated trailing line** ("no data lost at window end"). (The initial ruling sent only complete lines; implementation converged on drain-at-end, friendlier to progress bars / slow lines—partial lines become visible immediately rather than being held indefinitely.)
- `truncateTail`'s maxBytes is a **hard cap**: if the last retained line alone exceeds it, truncate that line's tail by bytes at a UTF-8-safe character boundary; result always ≤ maxBytes, no U+FFFD overflow
- `truncateTail`'s `totalLines`: original text's line count; empty string = 0 lines. On truncation the first output line is the marker `… (truncated: showing last K of N lines)`
- `formatTaskNotification`: see §4.5. Merge multiple events into one `<pi-famulus-wake kind="task">`; command/preview must be XML-escaped (`& < >`); `exitCode:null` omits `exit-code`
- `formatBackgroundNotice` is one-line task status (`⏵ sh_x running in background · /tasks`); no-poll/end-turn guidance goes only into model-facing tool guidelines
- **Daemon spawn must explicitly pass `--home <resolvedHome>`** (`pi-famulus --home X daemon`); never rely on inheriting PI_FAMULUS_HOME—the caller's home may come from an explicit override rather than the environment (actual bug found in end-to-end integration on 2026-09-17)
- CLI `status` prints aggregate counts (version/pid/uptime/session count/task count); use `sessions` for session details
- Monitor `timeout_ms` is enforced **by the extension** (send manager `timeout_ms:null`): a manager hard kill would degrade timeout notification into ordinary task_exited, unable to produce a timeout-class `monitor-terminal` wake; if the extension dies, the manager's zero-connection cleanup is the fallback
- For foreground-completed commands the extension fetches only a **512KB tail window** from the manager (not all output); `details.truncation.totalBytes` uses the manager's `total_size`

```ts
// extension/src/monitor-batching.ts
export interface LineBatcherOptions {
  flushMs?: number;          // batching window, default 200
  maxLineChars?: number;     // per-line retained-text cap, default 500
  maxBatchChars?: number;    // per-batch retained-text cap, default 3000
  onFlush: (text: string, info: { truncated: boolean; omittedChars: number }) => void;
}
export class LineBatcher {
  constructor(opts: LineBatcherOptions);
  push(chunk: string): void;   // feed raw output chunk (possibly no newline / multiple lines)
  flush(): void;               // emit current buffer immediately (including a partial trailing line)
  dispose(): void;             // flush + clear timer
}

export interface RateLimiterOptions {
  capacity?: number;          // default 10
  refillIntervalMs?: number;  // default 2000
  refillAmount?: number;      // default 1
}
export class RateLimiter {
  constructor(opts?: RateLimiterOptions);
  tryConsume(n?: number): boolean;  // default n=1; false if insufficient
  dispose(): void;
}

// extension/src/format.ts
export interface TruncationInfo { truncated: boolean; totalLines: number; totalBytes: number }
export function truncateTail(
  text: string, maxLines?: number /*default 2000*/, maxBytes?: number /*default 51200*/
): { text: string } & TruncationInfo;

export interface TaskExitInfo {
  taskId: string; kind: string; command: string;
  status: "completed" | "failed" | "killed" | "orphaned";
  exitCode: number | null; durationMs: number;
  outputPath: string; preview: string;  // caller first truncates preview to 4000
}
export function formatTaskNotification(events: TaskExitInfo[], stillRunning?: WakeItem[], leadIn?: string): FormattedWake;  // §4.5
export function formatBackgroundNotice(taskId: string, command: string, outputPath: string): string;
export function formatMonitorEvent(description: string, taskId: string, batchText: string, status?: string): FormattedWake;  // §4.5
```

## Appendix B: M3-M5 interface signature contract (shared basis for subagent / comms / agents)

```ts
// ---------- extension/src/thinking-levels.ts (pure module, zero pi dependencies) ----------
export const VALID_THINKING_LEVELS = ["off","minimal","low","medium","high","xhigh","max"] as const;
export type ThinkingLevel = typeof VALID_THINKING_LEVELS[number];
export function isValidThinkingLevel(level: string): level is ThinkingLevel;
                              // single source of truth (pi SDK does not export the list; parity tests
                              // pin the levels). Consumed by agents/definition.ts and subagent/
                              // (model-spec.ts, tool.ts); subagent/types.ts mirrors the union

// ---------- extension/src/agents/ (M5, pure modules, zero pi dependencies) ----------
export interface AgentDefinition {
  name: string;                 // ^[a-z][a-z0-9-]*$
  description: string;          // required, nonempty
  tools?: string[];             // omitted: inherit defaultTools; []: communication only
  model?: string;               // "provider:id" | bare id
  thinking?: ThinkingLevel;      // off|minimal|low|medium|high|xhigh|max (src/thinking-levels.ts)
  systemPrompt: string;         // frontmatter body, trimmed
  source: "builtin"|"user"|"project";
  path?: string;                // no path for builtin
}
export interface LoadReport { definitions: AgentDefinition[]; errors: { path: string; error: string }[] }
export function parseAgentMarkdown(content: string, source: AgentDefinition["source"], path?: string):
  AgentDefinition;            // parse failure throws Error (with reason)
export function loadAgentDefinitions(opts: { userDir: string; projectDir: string }): LoadReport;
                              // three-tier merge: builtin < userDir(**/*.md) < projectDir(**/*.md), later same-name wins
export function resolveAgent(defs: AgentDefinition[], name: string | undefined): AgentDefinition;
                              // undefined → default "worker"; unknown name → throw (message lists available names)

// ---------- extension/src/subagent/model-spec.ts (pure function, zero pi dependencies) ----------
export interface ModelCandidate { provider: string; id: string; name?: string }
export type ModelResolution =
  | { ok: true; provider: string; id: string; thinking?: string; warning?: string }
  | { ok: false; error: "no-match"|"ambiguous"; candidates: string[]; thinking?: string; suffixHint?: string };
export function resolveModelSpec(spec: string, candidates: ModelCandidate[]): ModelResolution;
  // ① Strip ":<thinking>" suffix (VALID_THINKING_LEVELS = off|minimal|low|medium|high|xhigh|max, pi core parity)
  // ② Exact "provider/id" → unique exact bare id → case-insensitive id/name substring
  // ③ Full-spec no-match with an unrecognized suffix: strip it and retry (pi's
  //   allowInvalidThinkingLevelFallback); resolvable base → ok + warning on the result,
  //   still-unresolvable → the retried no-match/ambiguous, with suffixHint naming the bad
  //   suffix (modelResolutionError renders the hint in BOTH error shapes)
  // ④ Full-spec ambiguity never retries — ambiguity is semantic, not syntax
  // ⑤ Literal ids whose trailing ':segment' is NOT a valid level (OpenRouter ":exacto")
  //   match at ② before ③ ever fires; ids ending in a valid level (":high") are read as
  //   thinking overrides, never as literal ids
  // ⑥ A "provider:id" separator is never a thinking suffix. Known-provider /
  //   first-colon detection (case-insensitive; candidate.provider plus the first
  //   '/' segment of candidate.id) runs BEFORE ①, so "openai:off" / "openai:max"
  //   / "openai:nonexistent" stay hard no-matches. "gpt-5.2:off" and
  //   "openai:gpt-5.2:off" still take ①.

// ---------- extension/src/subagent/types.ts (M3 core types) ----------
export type ChildStatus = "pending"|"running"|"completed"|"failed"|"interrupted";
export interface ChildResult {
  status: "completed"|"failed"|"interrupted";
  text: string;                 // getLastAssistantText() or "(no output)"
  error?: string;
  attempts?: number;            // total generations (1 + resumes + stall retries); omitted when 1
  stalls?: number;              // stall detections in this user turn (only present if >0)
  durationMs: number;
}
export interface ChildRunRequest {
  childId: string;              // allocated by registry: "ch_" + 8
  runId: string;                // "run_" + 8
  name: string;                 // display name (tasks[].name, agent name, or ordinal)
  prompt: string;               // already interpolated
  agent: AgentDefinition;       // already resolved
  model?: string;               // subagent() parameter-level override
  timeoutMs: number;            // soft budget per turn (see §4.6 child lifecycle)
  depth: number;                // main session = 0, child = 1
}
export interface ChildHandle {
  readonly childId: string;
  readonly result: Promise<ChildResult>;          // resolves exactly once at terminal state
  steer(message: string): Promise<void>;          // running; terminal → throw
  followUp(message: string): Promise<void>;       // same, queued delivery
  resume(message: string, opts?: { timeoutMs?: number }): Promise<void>;
                                                  // terminal → continue. Resolves once the request is accepted (queued),
                                                  // not when the turn starts: abort drain and admission run afterwards.
                                                  // The new turn's result is a new Promise<ChildResult> (registry.getResult())
                                                  // opts.timeoutMs: the new turn's soft budget (default: spawn budget)
  extend(timeoutMs?: number): { deadlineAt: number; hardDeadlineAt: number | null };
                                                  // running → soft deadline = now + timeoutMs (default: spawn budget);
                                                  // otherwise throw. The hard ceiling never moves.
  interrupt(): Promise<void>;                     // abort; result resolves as interrupted
  status(): ChildStatus;
  lastEventAt(): number;                          // for watchdog
}

// Child-session adapter — wrap pi-runtime.ts's dynamic import in this interface; tests use fakes
export interface ChildSessionAdapter {
  prompt(text: string): Promise<void>;
  steer(text: string): Promise<void>;
  followUp(text: string): Promise<void>;
  abort(): Promise<void>;
  waitForIdle(): Promise<void>;
  getLastAssistantText(): string | undefined;
  isStreaming(): boolean;
  subscribe(listener: (event: { type: string }) => void): () => void;
  dispose(): void;
}
export type CreateSessionFn = (req: ChildRunRequest) => Promise<ChildSessionAdapter>;

export interface ChildRunner {
  start(req: ChildRunRequest): Promise<ChildHandle>;
}

// ---------- extension/src/subagent/registry.ts ----------
export interface RunRecord {
  runId: string; kind: "tasks"|"chain";
  children: { childId: string; name: string; agent: string; status: ChildStatus;
              result?: ChildResult; startedAt: number; endedAt?: number }[];
  status: "running"|"completed"|"partial"|"failed"|"interrupted";
  createdAt: number;
}
export interface RunRegistry {
  createRun(kind: RunRecord["kind"]): RunRecord;
  get(runId: string): RunRecord | undefined;
  list(): RunRecord[];
  handle(childId: string): ChildHandle | undefined;      // active and ended (undisposed) children remain reachable
  findChild(runId: string, childIdOrName: string): ChildHandle | undefined;
  lineage(runIdA: string, runIdB: string): boolean;      // M4 lineage check: v1 = same runId
  onTransition(cb: (run: RunRecord) => void): void;      // for fleet widget / notifications
  disposeRun(runId: string): void;
}

// ---------- extension/src/comms/ (M4, depends only on this interface, no subagent implementation imports) ----------
export interface CommsHost {
  // Implemented by subagent registry (wired during integration)
  getChild(childId: string): { handle: ChildHandle; runId: string; name: string; status: ChildStatus } | undefined;
  listChildren(): { childId: string; runId: string; name: string; status: ChildStatus }[];
  sameRun(childIdA: string, childIdB: string): boolean;
  notifySupervisor(content: string): void;               // → NotifyCenter (triggerTurn/steer routing)
}
export interface MailboxEntry {
  ts: number; from: string; to: string;                  // "supervisor" | childId
  kind: "need_decision"|"progress_update"|"send"|"reply"|"broadcast";
  message: string; reply?: string;
}
export interface Comms {
  contactSupervisor(fromChildId: string, reason: "need_decision"|"progress_update", message: string):
    Promise<string>;        // need_decision → wait for reply text; progress_update → immediate "ok"
  reply(toChildId: string, message: string): void;       // no pending waiter → throw
  send(toChildId: string, message: string, delivery: "steer"|"queue"): Promise<"running" | "resumed" | "queued">;
  broadcast(runId: string, message: string, fromChildId?: string): Promise<string[]>;  // return delivered childIds
  pendingRequests(): { childId: string; name: string; message: string; sinceMs: number }[];
  log(runId: string, limit?: number): MailboxEntry[];    // default 20, ring 200/run
}
export function createComms(host: CommsHost): Comms;
```

**Wiring matrix (integration phase; none of the three parties may cross ownership boundaries)**:

| File | M3 agent | M4 agent | M5 agent |
|---|---|---|---|
| `src/subagent/**` | ✅ Owns | ❌ | ❌ |
| `src/comms/**` | ❌ | ✅ Owns | ❌ |
| `src/agents/**` | ❌ | ❌ | ✅ Owns |
| `src/index.ts` | ✅ Register subagent tool+widget | ❌ (wire during integration) | ❌ (wire during integration) |
| `src/notify.ts` `src/format.ts` | ✅ May add `formatSubagentNotification` | ❌ (supervisor notification formatting self-contained in comms/) | ❌ |
| `src/config.ts` | ✅ May add subagent section | ❌ | ❌ |

## 7. Milestones

| | Content | Status |
|---|---|---|
| M1 | manager (start/wait/output/stop/list/events/CLI) + bash override + task_* | ✅ 2026-09-17 |
| M2 | NotifyCenter + monitor tool | ✅ 2026-09-17 |
| M3 | subagent tool (InProcessRunner + tasks/chain + budget-triggered async + fleet widget) | ✅ 2026-09-17 |
| M4 | comms (contact_supervisor / agent_message) | ✅ 2026-09-17 |
| M5 | agent definition system | ✅ 2026-09-17 |

**Integration additions (2026-09-17, all compatible extensions of Appendix B)**:

- `ChildResult.warning?: string` / `ChildSessionAdapter.warning?: string`: channel for nonfatal warnings such as agent-definition model fallback; runner copies from session at settle
- `subagent` action adds `"models"` (no registry/run_id needed); `SubagentToolDeps.listModels` injects the candidate set
- `PiRuntimeDeps.getScopedModels`: whitelist candidate source; `modelCandidates()` exported for listModels reuse
- `CommsWithOrigin.dispose()`: on session_shutdown, resolve orphaned need_decision waiters with the timeout wording (do not leave them hanging)
- `src/comms/registry-host.ts`: CommsHost ↔ SubagentRegistry adapter (added during integration, self-contained F module)
- F's tool-layer routing violations (cross-run/self-send/missing parameters) return `details.ok:false` + error text, do not throw
- Child-session customTools always inject `contact_supervisor` + `agent_message` (child sender); include the `bash` variant only if the agent's tools contain bash
