# Host load scheduler

The daemon no longer caps how many subagents may run. Subagents start on a
zero-config ramp (the first five at once, then one extra every ~600ms). Shell
CPU is managed at the **shell execution layer**.

`maxLoad` in `~/.pi/agent/pi-famulus/config.json` (or under `PI_FAMULUS_HOME`)
is the only concurrency-related daemon setting:

| CLI key | Config field | Meaning |
|---|---|---|
| `max-load` | `maxLoad` | Positive float, `0` / unset / `"auto"` = logical CPU count, `"off"` / `null` = disable queueing |

Change it at runtime with `pi-famulus config set max-load 8` (or `auto`, `off`).
`pi-famulus top` can also step it with `[` / `]`. Successful changes append a
`load.changed` event and tell a running daemon to re-evaluate queued shells.

Stale `maxAgents` / `maxTest*` keys in an old `config.json` are ignored.

## Two-tier response

The daemon reads the 1-minute load average (`getloadavg` on Unix) plus a
short-lived decaying virtual load for freshly spawned shells (~15s), so a
burst is felt before `loadavg` catches up.

| Effective load | New `bash` / background shell |
|---|---|
| `< 0.7 × maxLoad` | Start immediately, `nice 0` |
| `0.7 × maxLoad` … `< maxLoad` | Start immediately, auto-renice the process group to 10 |
| `≥ maxLoad` | FIFO queue until load drops |

Unix non-root `nice` is one-way (`0 → 10 → 19`). Reniced tasks finish at low
priority; new tasks after load drops start at `nice 0`.

**Deadlock guard:** if no managed shell is running, a new shell is always
admitted (it can still be reniced).

**Monitor exemption:** `monitor` tasks are never queued behind `maxLoad`.

`status` and `pi-famulus top` report live load, the effective/configured
`maxLoad`, ncpu, and running / queued / reniced shell counts. Task rows show
`ni:<n>` and `queued(load)`. In `top`, `N` bumps a selected running task's
nice (`0 → 10 → 19`) or force-admits a selected queued shell.

## Work kind (display only)

Shell tasks still get a `work_kind` guessed from their command text for
`ls` / `show` / `stats` / `top`. It does not affect admission. Subagent
launches no longer send a `work_kind` parameter.

