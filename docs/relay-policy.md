# Standalone relay and hosted policy

Run `pi-famulus relay serve` as a separate process for zero-config operation
(default `<home>/relay`, `0.0.0.0:7443`, auto-generated `relay.pkcs8`, SQLite store,
and auto-enrolled local mesh root), or pass `--config /path/to/relay.json` for
explicit policy and limits. Starting the manager never starts a relay.

```json
{
  "bind": "0.0.0.0:7443",
  "http_bind": "127.0.0.1:7444",
  "transport": "dual",
  "ohttp_gateway": false,
  "allow_non_loopback_http": false,
  "sqlite": "relay.sqlite3",
  "tls_key": "relay.pkcs8",
  "roots": [{ "root_spki": "mesh-root.spki", "tenant": "example" }],
  "limits": { "handshakes": 64, "admitted": 128 },
  "plaintext_endpoints": false
}
```

Paths are absolute or relative to the configuration file. The SQLite parent
directory must exist; aliases resolve to the same canonical database and
exclusive process lock. On Unix, the relay account must own the database and
its parent directory (normally modes `0600` and `0700`); group or other
access is rejected, even if plaintext endpoints are disabled. New databases
are created with mode `0600` or stricter. Secure any existing SQLite sidecar
files to owner-only access, too. Limits are required and can be lowered from
the values shown. Default `transport` is `rpk`: TLS 1.3 raw public keys with hybrid post-quantum key exchange (`X25519MLKEM768`, `0x11ec`) preferred and automatic `X25519` fallback for classical peers. Set `transport` to `proxy` or `dual` to accept standard HTTPS WebSocket behind Cloudflare Proxy, `cloudflared` Tunnel, Caddy, or Nginx. `http_bind` defaults to loopback (`127.0.0.1:7444`); a non-loopback HTTP bind requires `allow_non_loopback_http`. Reverse-proxy identity headers are never trusted; the client still pins the origin Relay `spki_pin` with an application-layer Ed25519 challenge.

Setting `ohttp_gateway: true` (CLI `--ohttp-gateway`; forbidden with `transport: "rpk"`) enables the origin OHTTP Gateway alongside the plain HTTP v2 endpoints (`/relay/v2/{open,rpc,stream,poll,ack}`):

- `GET /.well-known/ohttp-gateway` serves the RFC 9458 `application/ohttp-keys` list persisted in `ohttp-keys.bin` (mode `0600`).
- `POST /ohttp` decapsulates RFC 9458 (`message/ohttp-req`, max **1 MiB**) and Chunked OHTTP (`message/ohttp-chunked-req`, max **5 MiB**, sealed chunks **16 KiB** max) BHTTP requests and routes only `POST /relay/v2/{open,rpc,stream,poll,ack}`.
- **Topology A** (self-hosted gateway behind an oblivious relay): `Client -> Cloudflare OHTTP Relay -> Self-hosted Relay (/ohttp)`.
- **Topology B** (edge gateway in front of origin HTTP v2): `Client -> non-CF OHTTP Relay -> Cloudflare OHTTP Gateway -> Self-hosted Relay (/relay/v2/*)`. Note: Cloudflare OHTTP Gateway rejects traffic relayed from Cloudflare's own OHTTP Relay, so Topology B requires a non-Cloudflare relay hop.

HTTP v2 / OHTTP authenticates every request with Ed25519 signatures bound to `spki_pin`, method, path, timestamp, nonce, body digest, and lease, protected by a bounded replay cache. Refusals the relay signs mean what they say; an unsigned status can come from any hop or gateway, so the client treats it as a connection problem and never as a verdict on its membership:

- `401` / `403`: the credential was refused. The client waits several minutes before it dials again.
- `409`: the lease ended (see below).
- `425`: the timestamp is more than five minutes off, or the request was already seen. The relay did not carry out this copy. An RPC refused this way ends the session and the client reconnects; a refused receive is tried again, and the client reconnects if none succeeds for 45 seconds. If a connection attempt is refused this way, the link status tells the user to check the clock.
- `429`: the device is over its request quota and nothing was carried out. The client repeats the RPC with a growing delay until the RPC's own deadline (five seconds), then reconnects.
- `503`: the relay is busy.

With `--ohttp-streaming auto` the client streams and falls back to polling when the path cannot stream. `415` and `501` cause that at once, other refusals such as `400` or `404` at the second one. Errors that may pass (`429`, `5xx`, timeouts, broken replies) have to last for 5 seconds, or for 15 seconds once streaming has worked in this session. If the path swallows streams without an answer, noticing takes the client's 35-second request timeout. While polling, the client tries a short stream after 5 minutes, then after 10, up to once an hour, and streams again if it works. Only statuses that the relay did not sign count here.

One lease is one client session, backed by the existing SQLite `ConnectionLease` table. `POST /relay/v2/open` starts it, ends any earlier HTTP or WebSocket session of that device, and returns the lease id that every other request must carry in `x-relay-lease`. A lease ends after 60 seconds without requests, on relay restart, or when the device connects elsewhere. Requests naming an ended lease get a signed `409`; the client must open a new one and republish its snapshot. Items are confirmed through `/relay/v2/ack` or the `acks` of the next receive. Anything unconfirmed when the next `poll` or `stream` starts is delivered again, so recipients must tolerate duplicates.

The relay scans a device's queued messages in the order it admitted them: a sequence the relay assigns when it stores a message, not the message's timestamp or id. That is the order among the messages it may deliver at that moment, not a promise about arrival. A message is passed over while its session is paused or while policy does not allow it, and it does not hold later messages back, for its own session or another. A message whose delivery was not confirmed is offered again once its claim is released (at the next receive, a reconnect or a relay restart) and can then arrive after newer ones.

A receive may set `max_deliveries` and list up to 64 `paused` sessions. Deliveries beyond that stay queued at the relay, while receipts and authority requests still arrive. The manager uses this so that sessions that stopped reading can neither overflow its queues and force a reconnect nor keep other sessions from receiving: one is paused at 128 unsettled deliveries or 4 MiB, and at 16 or 1 MiB once half of the manager's queue space is taken.

Over WebSocket the manager does the same with a relay that advertises `session-pause`. A `flow` request names the paused sessions and how many deliveries, and bytes of them, the connection may have been sent in all: 128 deliveries and 256 KiB ahead of what the manager has read. It applies until the next one and is forgotten with the connection. Such a connection is also written up to 16 deliveries or 1 MiB per 250 ms poll; any other gets one per poll. With an older relay nothing holds a session back: a session that stops reading fills its queue of 256 deliveries, the manager reconnects to release the claims, and they are delivered again. Dropping only the delivery is not an option there, because the relay releases a claim when the connection ends and at no other time: the message would wait, and could expire, while later ones overtook it.

### Extensions and older peers

Neither side of the wire ignores what it does not know: the relay closes on a request it cannot decode, and the manager refuses unknown fields. A relay therefore names its extensions in the `x-relay-features` response header of the WebSocket upgrade and of the HTTP v2 `open`, which older managers ignore, and a manager uses an extension only on a connection that named it. Old and new managers and relays work together as before. A proxy or gateway that drops the header only turns the extensions off.

With `directory-revision`, a `list` request names the revision the manager holds, and the relay answers `list_unchanged` while it would send the same reply. The revision is a digest of that reply and of a value new in each relay process, so anything that changes what this device may see changes it. The manager checks the expiry of the directory it holds as often as before.

With `directory-push`, a `list` may also ask to `watch`. The relay then sends a `directory` frame with the current revision about a quarter to half a second after the directory changes, gathering a burst into one, and every 20 seconds regardless, which repairs a lost one. Connects, disconnects and published manifests are noticed as they happen; a policy change when the `Authorizer` moves its `generation`, and otherwise, like expiry, at the next 20 second frame. The manager lists after connecting, when a pushed revision differs from the one it holds, and when none has arrived for 60 seconds. Over WebSocket it pings the relay every 3 seconds, and after waking, and reconnects if not a byte comes back within 15 seconds, or 5 after waking; a frame that is still arriving counts. Over OHTTP the frame arrives in `poll` and `stream` responses, and the manager still lists every 3 seconds, answered unchanged while nothing is new, to notice a dead relay.

Without `directory-push`, the manager lists the mesh directory every 3 seconds. A relay refuses to list one larger than its 1 MiB reply; the manager then keeps its link and the last verified directory, which expires as usual, and `pi-famulus` shows `relay directory too large` as the link reason.

Limits of the HTTP listener:

- At most `2 * (admitted + handshakes)` connections that are not doing authenticated work. A new one beyond that closes the oldest such connection instead of being refused. Upgraded WebSockets, running requests, waiting receives, and the protected answers described below do not count.
- A request body has to arrive within 5 seconds and takes no request slot meanwhile. A complete request waits at most 2 seconds for a slot, then gets `503`. Bodies and unsent whole responses share 64 MiB; beyond that the oldest unfinished uploads and unprotected responses are dropped. A body stops counting once the relay has decoded it, so a waiting receive holds none of this.
- The answer to an admitted request is safe from being closed that way until it is sent, because the request may already have taken effect. This covers at most 8 answers and 6 MiB per device, and 32 MiB in total. Answers beyond that are sent too, but may be dropped when the listener is full. Receives have their own limit below.
- The decoded body of anything but an RPC may have at most 64 KiB, otherwise the relay answers `413`. That fits 512 acks and 64 paused sessions.
- `/relay/v2/*` requests without a current credential and timestamp are refused before their body is read.
- A connection whose peer accepts no data for 10 seconds while some is waiting is closed. Idle WebSockets and streams are not affected.
- One current `poll` or `stream` per lease, and at most 4 per device including responses not fully read. Unsent deliveries over HTTP use at most half of the relay's delivery memory, so WebSocket clients keep the rest.
- At most 32 first-credential or renewal requests wait for a mesh root, 16 per root and 2 per device.
- Live HTTP sessions count against `admitted`.

These limits keep the relay usable during a flood of unauthenticated connections, but they do not stop one. An attacker who opens connections faster than real requests complete still displaces some of them, and invalid OHTTP requests cost the relay decryption time. Put a proxy with connection and rate limits in front of a public listener.

Provision a dedicated Ed25519 PKCS#8 DER TLS key and keep it across restarts
(e.g. `umask 077; openssl genpkey -algorithm ED25519 -outform DER -out relay.pkcs8`).
On Unix the key file must not grant any group or other access. Each
`root_spki` is an existing mesh root's **public** Ed25519 SPKI in DER, not a
private key or a fingerprint. Root and tenant assignments are explicit and
one-to-one. Preserve the assignment while reusing the database; a different
assignment uses a different Store namespace. The root fingerprint itself is
a valid tenant name and preserves the legacy root-named namespace.

Startup validates configuration, TLS, and SQLite before listening. Readiness
prints JSON with `listen` and `spki_pin` (lowercase hex SHA-256 of the server
SPKI). Distribute this pin over a trusted channel for the manager's relay
configuration; it is not a TOFU handshake. Encrypted device messaging has no
CA, bearer, legacy Go-protocol, or plaintext fallback. Plaintext webhook routing
is a separate, explicit dual opt-in: the relay must set `plaintext_endpoints`
and the endpoint-owning manager must publish that endpoint with
`relayPlaintext = true`. SIGINT and, on Unix, SIGTERM stop acceptance and bound
shutdown of the connection tasks and SQLite worker.

## Cryptography and policy are separate

The relay does not own a mesh root or issue or accept administrative metadata
as Member credentials. A connection first proves possession of the device key — either TLS raw-public-key
handshake (`rpk`) or an application-layer Challenge-Response bound to the same SPKI (`proxy`) — then presents a valid Member
credential for that same key under a configured root. Only that path can mint
`VerifiedAdmission`. A private adapter cannot use a bearer token, an unverified
header, a tenant record, or an arbitrary `Principal` to enter Store.

- **TenantResolver** maps an already verified root to an active tenant. An
  absent or inactive record fails closed. The standalone relay loads static
  enrollments on startup and rejects duplicate assignments. To deactivate a
  tenant, remove its enrollment and **restart the standalone relay**. All
  standalone config changes require a restart; there is no live reload.
  Removing an enrollment does not delete its stored rows.
- **Authenticator** maps the sealed fact within that tenant to a principal.
  Adapters can delegate to `MemberAuthenticator` after additional checks.
  The core rechecks the assigned tenant, root, and subject. The only wire
  principal is a **Device**, including the device hosting an endpoint inbox.
- **Authorizer** receives `List`, `Resolve`, `Send`, `ClaimEndpointInbox`,
  or `Deliver` within the active tenant/root. Both `List` and `Resolve`
  must permit the device before its signed directory manifest is disclosed.
  The relay checks `Resolve` and `Send` for new submissions, even when a
  client retained a route. `Deliver` separately checks disclosure to a
  device of a message, inbox item, or delivery result. Store still enforces
  tenant, owner, and lease scope. A denied send or endpoint status looks
  like a missing route; a denied claim or push looks like no item.

All three adapters return `Result`. An adapter error logs only the policy
stage and does not grant access. Tenant activity is rechecked on connect,
inbound RPCs, and when there is an outbound candidate, not on idle polls.

Policy sees device fingerprints, action and routing metadata (target, message
ID, and whether delivery is to a plaintext endpoint), not message bodies.
The relay itself stores opaque device envelopes and cannot decrypt them. Device prekey announcements and HPKE sealed envelopes default to hybrid post-quantum `X-Wing` (`SUITE_ID = 0x0002`, 1216-byte public key, 1120-byte encapped key) while retaining `SUITE_X25519` (`0x0001`) verification and decryption compatibility for legacy peers.
The signed webhook path is a separate exception. `plaintext_endpoints`
(default `false`) must be enabled to accept snapshots with endpoint rows,
submit plaintext, or use the endpoint inbox or status RPCs. A disabled relay
will not list old signed manifests containing endpoint rows. Hosts can still
publish device-only snapshots and send encrypted device traffic. When enabled,
the relay can read endpoint bodies even though policy does not receive them.
Disabling endpoints or changing policy does not erase stored data or metadata
that was already disclosed.

Private wrappers can supply concrete adapters to the generic
`RelayPolicy::new` and `RelayServer::prepare`; no plugin loader or hosted
control plane is required by the open-source binary. Adapters run
synchronously at admission and routing boundaries, so they must use bounded
local decisions rather than blocking on a private control plane. A Store
namespace stays root-scoped even if a custom resolver reuses a tenant name.
