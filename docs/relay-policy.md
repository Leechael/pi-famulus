# Standalone relay and hosted policy

Run `pi-famulus relay serve --config /path/to/relay.json` as a separate
process. Starting the manager never starts a relay.

```json
{
  "bind": "127.0.0.1:7443",
  "sqlite": "relay.sqlite3",
  "tls_key": "relay.pkcs8",
  "roots": [{ "root_spki": "mesh-root.spki", "tenant": "example" }],
  "limits": { "handshakes": 64, "admitted": 128 }
}
```

Paths are absolute or relative to the configuration file. The SQLite parent
directory must exist; aliases resolve to the same canonical database and
exclusive process lock. Use a service-owned, access-restricted directory: the
database can hold plaintext endpoint submissions. Limits are required and can
be lowered from the values shown. The listener uses TLS 1.3 raw public keys;
it is not an HTTP endpoint behind a TLS-terminating proxy.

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
configuration; it is not a TOFU handshake. There is no CA, plaintext, bearer,
or legacy Go-protocol fallback. SIGINT and, on Unix, SIGTERM stop acceptance
and bound shutdown of the connection tasks and SQLite worker.

## Cryptography and policy are separate

The relay does not own a mesh root or issue or accept administrative metadata
as Member credentials. A connection first proves TLS SPKI possession, then
presents a valid Member credential for that same key under a configured root.
Only that path can mint `VerifiedAdmission`. A private adapter cannot use a
bearer token, an unverified header, a tenant record, or an arbitrary
`Principal` to enter Store.

- **TenantResolver** maps an already verified root to an active tenant. An
  absent or inactive record fails closed. Enrollment adds a public-root
  assignment; deactivation reserves the assignment but rejects further use.
  Duplicate assignments are rejected. The default standalone relay loads
  static enrollments on startup.
- **Authenticator** maps the sealed fact within that tenant to a principal.
  The core rechecks the assigned tenant, root, role and subject. Today the
  verified wire principal is a **Device**, including the device hosting an
  endpoint inbox. **Endpoint** is a distinct role, not a standalone login
  or an alternate path to device credentials.
- **Authorizer** receives one of `List`, `Resolve`, `Send` or
  `ClaimEndpointInbox` within the active tenant/root. The default permits
  the verified device role; Store still enforces tenant, owner and lease
  scope. A signed directory manifest is filtered as a unit: both list and
  resolve must allow its device. Resolution on a manager is local to its
  verified directory; the relay rechecks resolve and send before mutation
  even when a client retained a handle. A denied send looks like a missing
  route, and a denied claim looks like an empty inbox.

Policy sees device fingerprints, action and routing metadata (target, message
ID, and whether delivery is to a plaintext endpoint), not message bodies.
The relay itself stores opaque device envelopes and cannot decrypt them.
The signed, explicitly plaintext webhook path remains a separate exception:
the relay can read the endpoint body even though policy does not receive it.
Policy changes do not erase previously disclosed metadata or rewrite already
accepted messages.

Private wrappers can supply concrete adapters to the generic
`RelayPolicy::new` and `RelayServer::prepare`; no plugin loader or hosted
control plane is required by the open-source binary. Adapters run
synchronously at admission and routing boundaries, so they must use bounded
local decisions rather than blocking on a private control plane. A Store
namespace stays root-scoped even if a custom resolver reuses a tenant name.
