# Async rejection delivery

**Status:** Accepted.
**Decision:** Terminal child state on disk is not delivery. A parent wake is retried under the live parent session until `notify()` succeeds or the retry budget is spent; a detached resume rejection settles the turn and takes the same wake path; best-effort reconcile/shutdown still swallows the exception but records a coded WARN and a queryable error on the session or task row.

Lain v3 qualification of PR #143 (commit `88eb06a`) found three holes where an async rejection after persist left the child terminal and the parent silent.

## Entity: TerminalWake

STATE | TRIGGER | SOURCE | NEXT STATE | INVARIANT
------|---------|--------|------------|----------
running | child settles | runner | finished | disk record is terminal
finished | run-done wake is about to be injected | onTerminalWake | persisted_undelivered | `wake_due: true` is written ahead of the injection; this is **not** delivery
running | finished while no parent was attached | adopt | persisted_undelivered | the terminal status and `wake_due: true` are one write, ahead of the wake
persisted_undelivered | `notify()` succeeds | NotifyCenter | injected | in-process dedupe key is recorded **after** success; `wake_due` stays true
injected | next `message_end` or `agent_settled` after the wake's own `message_end` | extension | delivered | the parent session has the entry; `wake_due: false`, only for the same run and turn
persisted_undelivered | `notify()` / persist callback throws | NotifyCenter / onTerminalWake | persisted_undelivered | retry under this parent session; `wake_due` stays true
persisted_undelivered | retry budget spent | extension | undelivered_exhausted | `WAKE_UNDELIVERED` WARN; `wake_due` stays so reconnect can still replay
persisted_undelivered / injected | parent reconnects, not in session file | adopt | injected or persisted_undelivered | replay is the durable ack path
persisted_undelivered / injected | parent reconnects, already in session file | adopt | delivered | no new inject; `wake_due: false`
delivered | reconnect / second observer | adopt / tool | delivered | no duplicate inject while the session file already has the wake
finished | a new turn starts | registry | running | `wake_due: false`; the turn number never goes back, also across a restart
finished | result returned as the tool result | tool | delivered | `wake_due` is never set
running | detached `resume()` background promise rejects | runner | finished | result promise settles `failed`; same wake path as a normal settle
any | reconcile / `shutdown_session` throws | extension | same | exception is swallowed; `SHUTDOWN_SESSION` / `RECONCILE_*` / `RECOVER_SESSION` WARN; last error is queryable on the session or task row

A delivery that produces no extension `message_end` (a compaction flush, leftovers at dispose) leaves `wake_due` true until the next session start finds the wake in the file. The flag may be stale-true for a while; it is never stored on an unfinished record and must never be stale-false.

Invalid: treating persist or `runDoneSent` as an ack (`[rejected]` — that is the qualification bug).

Retention honours the flag. The daemon does not remove a gone session's directory while a finished agent record in it has `wake_due: true`, with no expiry and without counting it toward the session cap; the extension's record trim skips such a record.

## Invariants

1. A terminal child result reaches the parent session, or `wake_due` remains true (with a `WAKE_UNDELIVERED` record once the retry budget is spent).
2. In-process exactly-once (`runDoneSent`) is recorded only after `notify()` returns without throwing.
3. `resume()` after acceptance never leaves `result` pending: a background throw settles `{status:"failed"}`.
4. Reconcile and shutdown stay best-effort (they do not fail the session lifecycle) but are never silent after a throw.

## Later changes

2026-12-28, implementation:

- The completion wake is per run, not per child. A run picked up after a parent restart writes `wake_due: true` for each child that ended unattended and sends one report when no child of the run is live, so a child's wake can wait for a live sibling.
- "Queryable on the session or task row" (the last row of the table) depends on that write succeeding. When the record of a warning cannot be written, only the event log has it (the warning, then `warn.unrecorded`).
