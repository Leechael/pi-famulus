# Host & managed-task load scheduler

The daemon no longer caps how many subagents may run. Subagents start on a
zero-config ramp (the first five at once, then one extra every ~600ms). Shell
CPU is managed at the **shell execution layer**.

Two daemon settings in `~/.pi/agent/pi-famulus/config.json` (or under
`PI_FAMULUS_HOME`) control shell scheduling:

| CLI key | Config field | Meaning |
|---|---|---|
| `max-load` | `maxLoad` | Positive float, `0` / unset / `"auto"` = logical CPU count, `"off"` / `null` = disable queueing |
| `load-policy` | `loadPolicy` | `"hybrid"` (default), `"managed"`, or `"host"` |

Change them at runtime with `pi-famulus config set max-load 8` (or `auto`,
`off`) and `pi-famulus config set load-policy hybrid` (or `managed`, `host`).
`pi-famulus top` can also step `maxLoad` with `[` / `]`. Successful changes
append a `load.changed` event and tell a running daemon to re-evaluate queued
shells.

Stale `maxAgents` / `maxTest*` keys in an old `config.json` are ignored.

## Load signals (logical cores)

The daemon combines two signals, both measured in logical CPU cores:

1. **Calibrated host load:** real host CPU busy cores (`host_statistics` on
   macOS, `/proc/stat` on Linux, `GetSystemTimes` on Windows). While host CPU
   is below 85% of `ncpu`, real CPU utilization is used directly so macOS I/O
   wait does not inflate `loadavg`. Once host CPU reaches ≥ 85% of `ncpu`,
   `max(host_cpu_cores, loadavg_1m)` also reflects run-queue depth. Falls back
   to `loadavg(1m)` until two host CPU samples exist.
2. **Managed task load:** the sum of live process-group CPU (`live_cpu_percent / 100`)
   across running, non-queued managed shells, plus a short startup estimate
   (holding `1.0` core for 3s, then decaying to `0` by 15s) for live shells
   that have not yet completed two CPU samples. Exited shells and monitors
   contribute `0`.

## Policies & progressive response

Load protection is back-loaded so priority throttling (`nice`) acts first and
queueing only curbs CPU-hungry tasks:

- **Auto-renice (`nice 10 → 19`):** triggered whenever load reaches
  `0.7 × maxLoad` (`managed` or `host` load under `hybrid` / `managed`; `host`
  load under `host`). Already-running shells drop to `nice 10` on elevated load
  and escalate to `nice 19` when pressure actually queues a new shell. Unix
  non-root `nice` is one-way (`0 → 10 → 19`); new tasks after load drops start
  at `nice 0`.
- **Lightweight command exemption:** simple inspection/file/git commands
  (`ls`, `cat`, `ps`, `rg`, `head`, `tail`, `git status`, `echo`, etc.) are
  never queued and add `0` startup virtual load (they still inherit `nice 10`
  under elevated load, and any compound command containing a build/test/lint/
  script command is NOT exempt).
- **Queueing (`≥ maxLoad`):** applies only to non-lightweight shells, according
  to `loadPolicy`:
  - `hybrid` (default): queues when `managed_load ≥ maxLoad` **or** when
    `host_effective ≥ maxLoad` and `managed_load ≥ floor`, where
    `floor = clamp(0.2 × maxLoad, 1.0, 2.0).min(maxLoad)`. Idle I/O shells
    (dev servers, `tail`, waiting commands) cannot deadlock new shells behind
    external host load.
  - `managed`: queues only when `managed_load ≥ maxLoad`. High host load still
    auto-renices shells without blocking spawns.
  - `host`: queues whenever `host_effective ≥ maxLoad` and at least one managed
    shell is running.

**Deadlock guard:** if no managed shell is running, a new shell is always
admitted (it can still be reniced).

**Monitor exemption:** `monitor` tasks are never queued behind `maxLoad` and do
not count toward managed shell load.

**Ending a queued shell:** a queued shell has no process. `stop`, the shutdown
of its session, the failure of the hosted subagent that owns it, and the
daemon's own shutdown cancel it: it leaves the queue, ends `killed`, and never
starts. An in-place upgrade does not carry the queue over; a shell queued at
the switch stays listed as queued until it is stopped.

`status` and `pi-famulus top` report effective load, configured/effective
`maxLoad`, active `loadPolicy`, calibrated host CPU / `loadavg(1m)`, managed
task load, ncpu, and running / queued / reniced shell counts. Task rows show
`ni:<n>` and `queued(load)`. In `top`, `N` bumps a selected running task's
nice (`0 → 10 → 19`) or force-admits a selected queued shell.

## Work kind

Shell tasks get a `work_kind` guessed from their command text for `ls` / `show`
/ `stats` / `top`. Admission uses the same lexer to exempt purely lightweight
commands (`is_lightweight_shell`) from queueing; heavy kinds (`build`, `test`,
`test-suite`, `lint/type`, `other`) follow the active `loadPolicy`. Subagent
launches do not send a `work_kind` parameter.
