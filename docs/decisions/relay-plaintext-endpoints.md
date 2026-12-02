# Relay webhook plaintext exception (M2 slice 5)

Device-to-device relay messages are HPKE ciphertext. Webhooks are an opt-in
exception: a manager can advertise only endpoints in its local configuration.
A valid root-signed Member and the owner device's canonical manifest signature
bind `plaintext: true`, the exact `webhook/name`, owner fingerprint and
Member machine label, endpoint generation and expiry. Mesh peers accept the
same signed row, also bound to the authenticated peer. There is no device-send
fallback to this exception.

Use `webhook/name@<owner-fingerprint>` on the relay, or the exact
`webhook/name@machine` when that machine label is independently pinned. On
direct mesh, the authenticated peer's exact label also works. Bare names and
partial matches never select webhooks. A full unqualified `webhook/name` can
select only a *local* configured webhook. A directory listing flags the
exception before send; send, receipt, and message status report
`last_hop: "unencrypted"`.

The separately versioned endpoint submission contains a **readable body**.
The relay holds it with signed admission metadata in the owner-qualified
endpoint inbox. It stores no local webhook URLs, secrets or HTTP auth
configuration. The owner may be offline while its signed row is valid. The
Store bounds each claim to one item and maintains FIFO within the endpoint
generation; reconnects fence the old lease. The Store drops the logical
plaintext body on settlement or expiry (not a secure-erasure guarantee for
backups or SQLite storage).

| Inbox transition | Initiator | Invariant |
| --- | --- | --- |
| Absent → queued | Authenticated sender | Exact current owner/generation and origin-scoped message commitment |
| Queued → claimed | Current owner lease | Live FIFO head; random claim nonce scoped to the lease |
| Claimed → queued | Owner release or replacement lease | Old lease/nonce cannot settle |
| Claimed → delivered/dropped | Owner confirms HTTP success or proves no transmission | Owner signature binds endpoint, generation, origin, message ID and content commitment |
| Claimed → unknown | Owner cannot prove the HTTP outcome, including on crash recovery | No signature and no repeat POST; the relay clears the body so the next item can progress |
| Pending → expired → collected | Deadline / Store maintenance | No new delivery after expiry; bounded GC and separate dedup retention |

The owner reserves a POST durably before invoking the webhook transport.
A hosted delivery uses one HTTP attempt; a replay returns the recorded result
without a second POST. If a crash leaves the HTTP outcome ambiguous, recovery
does not retry or report success. As an external HTTP operation cannot be
committed atomically with the local ledger, this provides **at-most-once**
execution across replay/restart, not guaranteed delivery after a crash.
Ordinary local webhook retry policy is unchanged.

The owner-local adapter handles internal `endpoint_ingress`: either an
exact configured endpoint with its nonempty secret, or a short-lived owner
assertion bound to a current endpoint generation, recipient device and exact
session, message ID, and body. The owner adapter can create that assertion
after the same local secret check; a trusted adapter passes it to the
recipient's local ingress socket. This is not a CLI `send --as`, a relay
impersonation call, or a general device send. Both ingress variants inject
`unverified_source: true` and do not issue device-source proofs. The
recipient records the exception in its ledger and displays the provenance.

**M3 seam:** endpoint admission and the inbox operate on an authenticated
device lease for the existing Store's tenant. The reference wire server
continues to live in the conformance harness; production managers only dial.
No wrapper, policy trait, endpoint principal, or hosted ingress network
adapter is introduced here.
