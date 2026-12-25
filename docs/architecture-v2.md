# Architecture v2

This record evolves the lab from a coding-only star into a mesh of identical daemons. Every machine still runs the same binary and the same schema. Human identity (`actor_id`) is separate from the machine that relays the request (`node_id`).

The drafts and the critic notes were reviewed against the live daemon. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so.

## Collisions found in this review

| Item | Collision | Resolution |
| --- | --- | --- |
| DR-62 `code` early stop on `CONSENSUS:` versus the earlier unanimous-stop rule | The previous phase stopped every graph only on unanimous consensus. The critic restores early stop for `code` and keeps unanimous stop for `debate` | `code` stops when a seat returns consensus with nothing left open. `debate` (`free` / `free/…`) stops only when every seat in the pass agreed, or when the round cap is hit |
| DR-63 delegate every RoleGraph, including a private laptop project | A private tree is not on the hub. Delegating it without a `TaskSnapshot` either leaks the tree or runs with no context | Phase 1 delegates public and shared threads, including their RoleGraphs. A private channel stays on the node that owns it. `TaskSnapshot` remains DR-64 |
| DR-71 invite QR versus "the UI has no QR" | A login QR would be a login screen. An invite QR is a one-time claim payload | `xmeshd` still has no login screen and no QR login. `xmeshd actor invite` may print a one-time claim URL. The QR, if shown, is that invite, not a login |
| DR-71 bearer tokens, WebAuthn, and gateway-managed keys | Those are credentials. `xmeshd` stores no passwords and no web sessions | They live only on `xmesh-gate`. The gate vault stays outside the repo. Native clients keep the private key on the device. A thin PWA may let the gate hold a device key; that is a gate trust concentration, not an `xmeshd` login |
| DR-71 "implement WebAuthn and mobile Keychain inside this tree" | Keychain and Passkey are OS client features | This tree ships the gate proxy, bearer auth, claim, scopes, route allowlist, and actor-header injection. Passkey and hardware keystores stay on the client |
| Password, QR/2FA login, `token_hash` | UI has no login. OS user is the boundary | Still rejected |
| DR-60 two-layer signing wraps every UI request in the machine MAC | Lab UI HTTP has no client MAC. Requiring one would break the local browser session | Machine MAC stays on mesh transport (`SyncContexts`, share, join, task execution). Local UI HTTP stays unsigned and falls back to `actor_id = node_id`. A presented actor header must still verify |
| DR-71 native device key never leaves the phone, and the gate still injects an actor signature | The gate cannot sign with a private key it does not hold | A thin client lets the gate mint a device key and keep it in the gate vault. A native client keeps the private key, sends its own actor headers, and the gate forwards those headers after the bearer check. `xmeshd` never mints or returns a private key |

## DR-60. Actor vs. node

The UI has no login screen, passwords, QR/2FA, or `token_hash`. The practical trust boundary remains the OS user running the daemon, the lab HMAC, and machine keys ([security.md](security.md) DR-33).

- **Node identity (`node_id`):** Authenticates the physical machine via `node.node_key_path` and the transport MAC.
- **Actor identity (`actor_id`):** An Ed25519 keypair. `actor_id = blake3(pubkey)`. The `actors` table (`actor_id`, `pubkey`, `display_name`, `added_by_sig`, `scopes`, `revoked`) lives in every node's database and replicates in `SyncEnvelope`.
- **Two-layer request signing:** Signed clients attach `x-xmesh-actor`, `x-xmesh-actor-ts`, `x-xmesh-actor-nonce`, and `x-xmesh-actor-sig`. The relaying node still wraps the request with its machine MAC. An unsigned local UI session falls back to `actor_id = node_id`.
- **External access:** `xmeshd` stores no passwords. External clients either sign with a device-local Ed25519 key or pass through `xmesh-gate` (DR-71). The gate validates the external bearer, enforces scopes, and injects the actor headers.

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

Channels and threads carry `code`, `debate`, `research`, or `ops`.

- **`code`:** Semantic IR slices, `### CRITIQUE` / `### PATCH` / `### VERDICT`, hunk alignment, and early stop on `CONSENSUS` with nothing left open.
- **`debate`:** No `PATCH` extraction and no hunk alignment. A RoleGraph ends early only when every seat in the current pass reaches consensus with zero open issues, or when the round cap is hit.
- **`research`:** Web search and a report artifact. Reserved.
- **`ops`:** Bounded sub-agent diagnostics. Reserved.

`free` and `free/…` infer `debate`. Every other channel infers `code`. Each round writes a new stored message per seat. The page opens a new bubble for that seat in that round.

## DR-63. Hub-side graph execution

Every daemon declares optional `node.coordinator_priority` (default 100 on `mode: master`, 10 on `mode: node`). Zero means never coordinate.

**Phase 1 coordinator (configured hub):** While the lab runs with `node.mode: master` and `master_http`, the configured hub is the execution coordinator. When a node submits a public or shared thread, including a RoleGraph, it delegates execution to the hub via `POST /api/internal/run-graph` over the existing mesh/UI HTTP transport (mTLS only when TLS files are configured) and attaches as a passive event subscriber. The hub keeps running if the subscriber disconnects. A private channel stays on the initiating node.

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

`xmesh-gate` is a separate process. It is the only component that may face a network outside the lab. `xmeshd` itself is not published to the public internet.

- External clients speak HTTPS to the gate with `Authorization: Bearer <gateway_token>`.
- The gate checks the token, enforces the actor scope, and forwards to the lab daemon with `x-xmesh-actor*` headers and the gate's own node MAC when configured.
- Scopes: `read`, `submit`, `promote`, `approve`. Mobile enrollments omit `approve` unless the invite named it.
- `POST /api/gate/claim` burns a single-use invite. A native client sends its public key. A thin client may ask the gate to mint a device key and return a bearer token. `xmeshd` `POST /api/actor/claim` requires that public key and never returns a private key.
- The gate exposes `/api/*` and `/v1/*` and refuses `/api/internal/*`, `/api/mesh/*`, invite minting, and revoke.
- Actor signatures carry a timestamp (skew over 30 seconds is refused) and a nonce.
- `xmeshd actor revoke <actor_id>` writes a revocation row. Peers pick it up on the next sync.

Invite minting stays on a lab node: `xmeshd actor invite --name … --scope read,submit --ttl 10m`.

## SPEC. Behaviour now in the tree

1. Channel mode and trust tier as in DR-62 and DR-61.
2. `code` graphs stop early on consensus with an empty open list. `debate` graphs stop on unanimous consensus or the round cap.
3. A node with `master_http` forwards a public or shared `POST /api/chat` to the hub `POST /api/internal/run-graph` and streams the hub events back.
4. `actors` rows, invite claim, revoke, and actor-header verification when those headers are present.
5. `HostLoad` carries `coordinator_priority` and `coordinator_epoch`. A node with `master_http` follows the hub `GET /api/events` stream and re-emits those frames locally.
6. `xmesh-gate` binary: bearer check, scope check, claim proxy, internal-route deny, actor-header injection or native-header forward, and SSE pass-through.
7. Tests cover mode stop rules, actor sign/verify, invite claim, gate allowlist, and public-chat delegation decision. They do not call a live model.

## SPEC. What this does not change

- HTTP and HTTPS stay on every lab node.
- Approve stays the write path.
- The daemon does not train and does not substitute a sibling model.
- Empty replies and a reply that is only `</think>` stay errors.
- No lab secrets, hostnames, or addresses go into this document or the tree.
