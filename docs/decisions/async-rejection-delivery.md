# Async rejection delivery

**Status:** Accepted.
**Decision:** Terminal child state on disk is not delivery. A parent wake is retried under the live parent session until `notify()` succeeds or the retry budget is spent; a detached resume rejection settles the turn and takes the same wake path; best-effort reconcile/shutdown still swallows the exception but records a coded WARN and a queryable error on the session or task row.

Lain v3 qualification of PR #143 (commit `88eb06a`) found three holes where an async rejection after persist left the child terminal and the parent silent.

## Entity: TerminalWake

STATE | TRIGGER | SOURCE | NEXT STATE | INVARIANT
------|---------|--------|------------|----------
running | child settles | runner | persisted_undelivered | disk record is terminal; `wake_due` is set; this is **not** delivery
persisted_undelivered | `notify()` succeeds | NotifyCenter | delivered | parent session has the wake; in-process dedupe key is recorded **after** success
persisted_undelivered | `notify()` / persist callback throws | NotifyCenter / onTerminalWake | persisted_undelivered | retry under this parent session; `wake_due` stays true
persisted_undelivered | retry budget spent | extension | undelivered_exhausted | `WAKE_UNDELIVERED` WARN; `wake_due` stays so reconnect can still replay
persisted_undelivered | parent reconnects, not in session file | adopt | delivered or persisted_undelivered | replay is the durable ack path
delivered | reconnect / second observer | adopt / tool | delivered | no duplicate inject while the session file already has the wake
running | detached `resume()` background promise rejects | runner | persisted_undelivered | result promise settles `failed`; same wake path as a normal settle
any | reconcile / `shutdown_session` throws | extension | same | exception is swallowed; `SHUTDOWN_SESSION` / `RECONCILE_*` / `RECOVER_SESSION` WARN; last error is queryable on the session or task row

Invalid: treating persist or `runDoneSent` as an ack (`[rejected]` — that is the qualification bug).

## Invariants

1. A terminal child result reaches the parent session, or a `WAKE_UNDELIVERED` record exists and `wake_due` remains true.
2. In-process exactly-once (`runDoneSent`) is recorded only after `notify()` returns without throwing.
3. `resume()` after acceptance never leaves `result` pending: a background throw settles `{status:"failed"}`.
4. Reconcile and shutdown stay best-effort (they do not fail the session lifecycle) but are never silent after a throw.
