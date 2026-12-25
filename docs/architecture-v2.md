# Architecture v2

This record evolves the lab from a coding-only star into a mesh of identical daemons. Every machine still runs the same binary and the same schema. Human identity (`actor_id`) is separate from the machine that relays the request (`node_id`).

The drafts and the critic notes were reviewed against the live daemon. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so.

## Collisions found in this review

| Item | Collision | Resolution |
| --- | --- | --- |
| DR-62 `code` early stop on `CONSENSUS:` versus the earlier unanimous-stop rule | The previous phase stopped every graph only on unanimous consensus. The critic restores early stop for `code` and keeps unanimous stop for `debate` | A `code` graph stops as soon as any seat returns `CONSENSUS` with nothing left open, matching the live daemon. `debate` (`free` / `free/…`) stops only when every seat in the pass agreed, or when the round cap is hit |
| DR-62 `code` stop only on a reviewer or architect seat | An earlier critic note limited the `code` early stop to those two roles. The live daemon stops on any seat | Withdrawn. The current critic text matches the live any-seat stop |
| DR-63 delegate every RoleGraph, including a private laptop project | A private tree is not on the hub. Delegating it without a `TaskSnapshot` either leaks the tree or runs with no context | The critic now states the earlier resolution. Phase 1 delegates public and shared threads, including their RoleGraphs. A private channel stays on the node that owns it. `TaskSnapshot` remains DR-64 |
| DR-71 invite QR versus "the UI has no QR" | A login QR would be a login screen. An invite QR is a one-time claim payload | `xmeshd` still has no login screen and no QR login. `xmeshd actor invite` may print a one-time claim URL. The QR, if shown, is that invite, not a login |
| DR-71 bearer tokens and gateway-managed keys | Those are credentials. `xmeshd` stores no passwords and no web sessions | They live only on `xmesh-gate`. The gate vault stays outside the repo. Native clients keep the private key on the device. A thin PWA may let the gate hold a device key; that is a gate trust concentration, not an `xmeshd` login |
| DR-71 Keychain and Keystore inside this tree | Keychain and Keystore are OS client features | This tree ships the gate proxy, bearer auth, claim, scopes, route allowlist, and actor-header injection. Hardware keystores stay on the client |
| Password, QR/2FA login, `token_hash` | UI has no login. OS user is the boundary | Still rejected |
| DR-60 / DR-71 wrap every forwarded request in the machine MAC | Lab UI HTTP has no client MAC. Requiring one would break the local browser session | The critic now states the earlier resolution. The gate forwards onto lab UI HTTP with no client machine MAC. `node_key` MAC stays on signed mesh and internal hops. A presented actor header must still verify |
| DR-71 native device key never leaves the phone, and the gate still injects an actor signature | The gate cannot sign with a private key it does not hold | The critic now states the earlier resolution. Thin PWA: the gate signs with the vault device key. Native client: the client signs, and the gate forwards those headers unchanged after the bearer check |
| DR-71 "instant" revocation across the gate and every node | Actor rows replicate on the next `SyncEnvelope`. The gate vault is a separate token map | The critic now states the earlier resolution. Revoke takes effect on the writing node at once, with no restart. Peers learn it on the next sync. The gate then purges the matching bearer |
| DR-71 gate learns revocation from `SyncEnvelope` | `xmesh-gate` is a reverse proxy. It is not a `ClusterService` peer and does not receive `SyncEnvelope` | The critic now states the earlier resolution. Peers replicate `actors.revoked` on the next sync. The gate polls the upstream actor row and purges the matching bearer. The gate does not join the mesh as a sync node |
| DR-71 "signed revocation tombstone" | Live revoke sets `actors.revoked` and replicates that row. It does not write a new actor signature | The critic now states the earlier resolution. Revoke sets `actors.revoked`. That row is the tombstone |
| DR-71 gate poll of the upstream actor row | There is no HTTP route that returns one actor. Invite, claim, and revoke are write routes. `SyncEnvelope` carries actors between daemons only | The critic now states the earlier resolution. `GET /api/actor/{actor_id}` is the lab-local read. The gate allowlist excludes it |
| DR-71 gate poll "on that same cycle" | The gate has no `SyncEnvelope` clock. Peer sync is a daemon push, not a gate timer | The critic now states the earlier resolution. The gate polls on its own short interval and purges once the upstream row reports `revoked` |

## DR-60. Actor vs. node

The UI has no login screen, passwords, QR/2FA, or `token_hash`. The practical trust boundary remains the OS user running the daemon, the lab HMAC, and machine keys ([security.md](security.md) DR-33).

- **Node identity (`node_id`):** Authenticates the physical machine via `node.node_key_path` and the transport MAC.
- **Actor identity (`actor_id`):** An Ed25519 keypair. `actor_id = blake3(pubkey)`. The `actors` table (`actor_id`, `pubkey`, `display_name`, `added_by_sig`, `scopes`, `revoked`) lives in every node's database and replicates in `SyncEnvelope`.
- **Two-layer request signing:** Signed clients attach `x-xmesh-actor`, `x-xmesh-actor-ts`, `x-xmesh-actor-nonce`, and `x-xmesh-actor-sig`. The relaying node still wraps a mesh hop with its machine MAC. An unsigned local UI session falls back to `actor_id = node_id`.
- **External access:** `xmeshd` stores no passwords. External clients either sign with a device-local Ed25519 key or pass through `xmesh-gate` (DR-71). The gate validates the external bearer, enforces scopes, and injects or forwards the actor headers.

A request whose actor headers are present and invalid is refused. A request with no actor headers keeps today's node-id author.

## DR-61. Trust tiers

| Tier | Name | What it is |
| --- | --- | --- |
| 0 | Dream / speculative | `free/` debates, idle banter, unverified background notes |
| 1 | Empirically verified | A change backed by `verify_command` going from fail to pass on a `dream/*` branch |
| 2 | Human approved | A signed Approve, or an operator promotion |
| 3 | Axiomatic | Lab invariants a background job cannot rewrite |

A `free/` channel is Tier 0. Preference export for Tier 0 returns no pairs.

## DR-62. Channel mode

Channels and threads carry an explicit or auto-inferred execution mode: `code`, `debate`, `research`, or `ops`.

- **`code`:** Semantic IR slices, `### CRITIQUE` / `### PATCH` / `### VERDICT`, and in-memory hunk alignment. The graph stops as soon as any seat returns `CONSENSUS` with zero open issues, matching the live daemon.
- **`debate` (`free` / `free/…`):** No `PATCH` extraction and no hunk alignment. A RoleGraph stops early only when every seat in the current pass reaches consensus with zero open issues, or when the round cap is hit.
- **`research` (target spec):** Web search and fetch through `browse.searx_url`, source citations, and a structured report artifact.
- **`ops` (target spec):** Bounded sub-agent delegation (`Hermes` and local tools) for lab diagnostics and maintenance.

`free` and `free/…` infer `debate`. Every other channel infers `code` until an explicit mode is stored. Each round writes a new stored message per seat. The page opens a new bubble for that seat in that round.

The live daemon infers only `code` and `debate`.

## DR-63. Hub-side graph execution

Every daemon declares optional `node.coordinator_priority` (default 100 on `mode: master`, 10 on `mode: node`). Zero means never coordinate.

**Phase 1 coordinator (configured hub, public and shared scope):** While the lab runs with `node.mode: master` and `master_http`, the configured hub is the execution coordinator for `public` and `shared` channels. When a node submits a public or shared thread, including a RoleGraph, it delegates execution to the hub via `POST /api/internal/run-graph` over the existing mesh/UI HTTP transport (mTLS only when TLS files are configured) and attaches as a passive event subscriber. The hub keeps running if the subscriber disconnects. A private channel stays on the owning node and is never sent to the hub without an explicit DR-64 `TaskSnapshot`.

**Phase 2 readiness:** `HostLoad` heartbeats carry `coordinator_priority` and `coordinator_epoch`. Later election and `GraphSnapshot` freeze/resume (`round`, `seat_index`, `Rolling`, `handoff_hops <= 3`) can use those fields without rewriting config.

## DR-64. TaskEnvelope and TaskSnapshot

A delegated public task may send `{ task_id, actor_id, channel, thread, git_ref, query, pipeline }`. The hub builds IR context from its local bare repo. A private local project stays local until a later `TaskSnapshot` capsule exists.

## DR-65. Compaction and rollback

The coordinator owns compaction. Round 0 is never evicted. Today's rolling state already keeps the latest patch, the previous delta, and the open issues.

## DR-66. Idle scheduler

Background work, when it exists, runs only on the active coordinator, and only when the mesh is quiet.

## DR-67. Background workloads

Background jobs never apply patches to working branches and never invoke model training inside `xmeshd`. Autonomous outputs land in ephemeral `dream/*` branches and Tier 0 or Tier 1 rows. Human Approve remains mandatory before any diff touches a live branch.

## DR-68. Event stream

`GET /api/events` is a multiplexed SSE stream. A node that delegated a public run also reads the hub stream and re-emits those frames locally.

## DR-69. Versioned artifacts

The side panel will hold a versioned artifact. Approve stays the only write path for a diff.

## DR-70. Debate and identity controls

Extend, promote, and manual handoff stay specified. The status bar shows the coordinator.

## DR-71. Edge auth gateway (`xmesh-gate`)

`xmeshd` has no login screen, no QR login, and never stores passwords, bearer tokens, or web sessions. External and mobile clients reach the mesh through `xmesh-gate`, a separate perimeter reverse proxy behind TLS termination on the lab edge. `xmeshd` itself is not published to the public internet.

### Trust boundary

- **External perimeter:** The client speaks HTTPS/SSE (`GET /api/events`) to the gate with a device-bound `Authorization: Bearer <gateway_token>`. The token lives only in the gate vault, outside this repository.
- **Internal mesh:** The gate terminates the bearer, enforces the device scope, and forwards onto standard lab UI HTTP routes. Those routes carry no client machine MAC. `node_key` MAC stays on signed mesh and internal hops.
  - Thin PWA: the gate signs with the device key in its vault (`x-xmesh-actor`, `x-xmesh-actor-ts`, `x-xmesh-actor-nonce`, `x-xmesh-actor-sig`).
  - Native client: the client signs with its device-local private key. The gate forwards those headers unchanged after the bearer check. Missing actor headers on a native bearer are refused.

### Scopes

Every enrolled actor key carries a capability list in the replicated `actors` table:

- `read`: Subscribe to `/api/events`, view channels, threads, telemetry pulses, and Tier 0–3 artifacts.
- `submit`: Post prompts, start RoleGraph runs on public or shared channels, extend debates, and steer active flights.
- `promote`: Endorse a Tier 0 item to Tier 2 knowledge.
- `approve` / `ops`: Approve a diff on a working repository, or invoke an ops sub-agent. Disabled by default on mobile enrollments.

### Invite and claim

1. Inside the lab, an operator runs `xmeshd actor invite --name "phone" --scope "read,submit" --ttl 10m`. The node stores `blake3(invite_code)` and prints a one-time claim URL. An optional terminal QR is that same claim payload.
2. The client claims over TLS at `POST /api/gate/claim` before the TTL ends.
   - Native client: the client generates the Ed25519 keypair on the device and sends only the public key. The gate burns the invite.
   - Thin PWA: the gate mints a device key, keeps the private key in its vault, registers the public key, burns the invite, and returns a scoped bearer token.

`xmeshd` `POST /api/actor/claim` requires the public key and never returns a private key.

### Replay, allowlist, revocation

- Proxied requests carry `x-xmesh-actor-ts` (skew over 30 seconds is refused) and a unique `x-xmesh-actor-nonce`.
- The gate exposes user-facing `/api/*` and `/v1/*`. `/api/internal/*` and `/api/mesh/*` return 403 at the edge. Invite minting and revoke stay on a lab node.
- `xmeshd actor revoke <actor_id>` sets `actors.revoked` in the local database. The writing node refuses that actor at once, with no daemon restart. Daemons replicate the updated `actors.revoked` row to peers via `SyncEnvelope`. `xmesh-gate` is an HTTP reverse proxy without a `SyncEnvelope` clock. It polls a dedicated lab-local upstream read route, excluded from the gate's external allowlist, on its own short interval and purges the matching bearer token from its vault once the upstream row reports `revoked`.

## SPEC. Behaviour now in the tree

1. Channel mode and trust tier as in DR-61. Live inference is `debate` for `free` / `free/…` and `code` otherwise.
2. A `code` graph stops early when any seat returns consensus with an empty open list. A `debate` graph stops on unanimous consensus or the round cap.
3. A node with `master_http` forwards a public or shared `POST /api/chat` to the hub `POST /api/internal/run-graph` and streams the hub events back. A private thread stays local.
4. `actors` rows, invite claim, revoke, lab-local `GET /api/actor/{actor_id}`, and actor-header verification when those headers are present.
5. `HostLoad` carries `coordinator_priority` and `coordinator_epoch`. A node with `master_http` follows the hub `GET /api/events` stream and re-emits those frames locally.
6. `xmesh-gate` binary: bearer check, scope check, claim proxy, internal-route deny, actor-header injection or native-header forward, SSE pass-through, and a short poll of `GET /api/actor/{actor_id}` that purges a revoked bearer.
7. Tests cover mode stop rules, actor sign/verify, invite claim, the lab-local actor read, gate allowlist, gate bearer purge, and public-chat delegation decision. They do not call a live model.

## SPEC. What this does not change

- HTTP and HTTPS stay on every lab node.
- Approve stays the write path.
- The daemon does not train and does not substitute a sibling model.
- Empty replies and a reply that is only `</think>` stay errors.
- No lab secrets, hostnames, or addresses go into this document or the tree.
