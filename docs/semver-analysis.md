# SemVer analysis for acton-service 0.48.0

Reviewed on 2026-12-24 against the [0.47.0 release](https://github.com/Govcraft/acton-service/releases/tag/acton-service-v0.47.0)
at `60280dc659a0d4183d771ae375e5af107f8f39c3`.

## Release recommendation

Publish **0.48.0** under `acton-service-v0.48.0`. The public API changes
require a new compatibility range under the [Cargo SemVer guidelines](https://doc.rust-lang.org/cargo/reference/semver.html).
For a pre-1.0 crate, increasing the minor version sets that boundary. The
workspace already declares 0.48.0 for the facade, core, audit and five storage
adapters. The CLI and integration harness remain private.

## Source compatibility

| Affected code | Upgrade action |
| --- | --- |
| Actor extensions, handles and `SupervisedChild` | Align direct Acton Reactive and `acton-tokio` dependencies with 12. The service prelude names the Acton traits `ActorRequest` and `ActorBroadcaster`. |
| `RequestId` accessors and parse errors | Use `mti` 2 for the exposed ID types. TypeID strings and stored UUIDs retain their format. Acton brings in `acton-ern` 4. |
| Consumers of `Error::Jwt` | Match the error from `jsonwebtoken` 12. Handle fallible HMAC key construction in direct calls. |
| `AppState` pool accessors | Replace writes through `*_lock()` with builder configuration. `PoolReader::read().await` returns an owned snapshot. |
| `PoolHealthSummary` literals | Supply the new `initialization` field. |
| `SharedRoomManager` | Pass an `ActorHandle` directly and clone it when sharing. Use typed requests for join errors and delivery counts. |

## Deployment considerations

- Host actor-backed services on multi-threaded Tokio. Use `try_build()` to
  handle duplicate extension registrations, failed required eager connections
  and unavailable key storage. Resolve an extension's current handle after a restart.
- Treat worker admission and completion separately. A task ID stays reserved
  until cleanup removes its terminal record. WebSocket fan-out skips the
  newest message for a client whose queue is full. A zero room idle timeout
  disables periodic checks for closed connections.
- Check the audit configuration when enabling the `audit` feature, which
  defaults logging on. Set a positive `cleanup_interval_hours` for retention.
  Custom stores must implement `purge_batch` to delete exactly the archived rows.
  Use `try_log` when callers need rejection feedback and `flush` to await writes.
- Reconcile duplicate active signing keys per service before applying
  `idx_signing_keys_active` on PostgreSQL, SQL Server or Turso, or initializing
  `signing_key_heads` on SurrealDB. Configure positive rotation and check
  intervals. A bootstrap file holds exactly 32 raw bytes and is used only to
  initialize a store without an active key.
- Custom rotation stores need atomic `replace_active_key`, migration of old
  rows through `set_missing_drain_deadline` and service-scoped
  `retire_expired_for` on shared stores. The trait defaults preserve source
  compatibility. Test these operations before enabling rotation.
- Rotation supports PASETO v4.local and JWT HS256. Tokens with key IDs require
  a matching unexpired key. Unnamed legacy tokens can use the static key.
- The move to `saml-rs` 0.11 preserves service configuration and the
  RustCrypto decryption opt-in. Verify the identity provider's request-signing
  preference, exact RelayState echo, signed assertions and audience restriction.

See the [actor extension guide](../acton-docs/src/app/docs/actor-extensions/page.md),
[audit guide](../acton-docs/src/app/docs/audit/page.md) and
[key rotation guide](../acton-docs/src/app/docs/token-generation/page.md)
for migration examples.

## Release validation

The [release workflow](ci.md) qualifies the tagged commit before publishing
in dependency order. Confirm the registry checksums and source revision for
all eight archives. A version decision alone supplies no qualification evidence.
