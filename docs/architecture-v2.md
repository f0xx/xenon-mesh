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
| 2 | Human approved | Lab HMAC Approve, or an operator promotion |
| 3 | Axiomatic | Lab invariants a background job cannot rewrite |

A `free` or `free/…` channel is Tier 0. Preference export for Tier 0 returns no pairs.

Live trust is inferred from the channel. DR-72 adds an optional row-level override. It does not rewrite this baseline.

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

Manual transit is live: `POST /api/internal/coordinator/transit` with `{to, from?, channel?, thread?}` and `xmeshd coordinator transit [--from <node>] <node>`. The hub stores the new coordinator, bumps the epoch, and returns a context snapshot of the hub and of `from` when that node is reachable. The call does not stop in-flight workers. A node forwards the request to the hub.

## DR-64. TaskEnvelope and TaskSnapshot

A delegated public task may send `{ task_id, actor_id, channel, thread, git_ref, query, pipeline }`. The hub builds IR context from its local bare repo. A private local project stays local until a later `TaskSnapshot` capsule exists.

## DR-65. Compaction and rollback

The coordinator owns compaction. Round 0 is never evicted. Today's rolling state already keeps the latest patch, the previous delta, and the open issues.

## DR-66. Idle scheduler

Background work runs only on the configured hub, and only when the mesh is quiet. DR-73 is the timer, quiet-mesh rule, and durable peer registry for that work. The timer stays off until `idle_jobs.enabled` is true.

## DR-67. Background workloads

Background jobs never apply patches to working branches and never invoke model training inside `xmeshd`. Autonomous outputs land in ephemeral `dream/*` branches and Tier 0 or Tier 1 rows. Human Approve remains mandatory before any diff touches a live branch. DR-73 names the allowed workloads. DR-72 keeps those outputs out of production retrieval until Approve or a note promotion.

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

## DR-72. Epistemic quarantine (`trust_tier`)

Live on this branch. Extends DR-61. Channel inference stays the baseline.

### Live baseline and optional override

In the live daemon, baseline trust comes from channel mode. `free` and `free/…` are Tier 0. Every other channel, including public, shared, and private coding channels, is Tier 2. Private channels stay on the owning node (DR-63).

`context_entries.trust_tier` is optional and nullable (`0..=3`, default `NULL`). `NULL` keeps channel inference, so indexed repository files and ordinary operator notes are not relabeled. A non-null value applies only to a newly written autonomous row or an explicitly promoted row. Indexed files are not Tier 1. Ordinary unsigned chat is not approved Tier 2.

Exact `free` and `free/…` skip repository `IrContext`. Production retrieval and `/api/preferences/export` also drop every Tier 0 and Tier 1 row.

### Tier 0 and Tier 1

- **Tier 0 — dream / speculative:** Output from `free` / `free/…`, `idle_banter`, unverified background drafts, Red-team failing reproductions, and any run whose `verify_command` is empty or fails. Excluded from production `IrContext` and preference export.
- **Tier 1 — empirically verified:** Minted only when a background job runs in an ephemeral `dream/*` worktree and `verify_command` goes from fail to pass (`exit_code == 0`). A Tier 1 row stays a review artifact. It never auto-applies to a working branch, and it stays out of production `IrContext` until Approve lands the change in the live repository.

### LoRA isolation

Preference pairs come only from an explicit operator Useful / Avoid vote on one prompt. Debate transcripts, Approve, and autonomous Tier 1 diffs are not exported as LoRA pairs without that vote. Training stays outside `xmeshd`.

### Promote versus Approve

- **Non-code notes and digests (`Tier 0` → `Tier 2`):** An operator promotion lifts a Tier 0 note or contradiction digest into Tier 2 retrieval. An unsigned local UI session acts under the local OS user / `node_id` boundary (DR-60). An enrolled external client needs the `promote` scope through `xmesh-gate` (DR-71).
- **Code diffs (Approve only):** Promote never lifts an unapplied code diff into Tier 2. A Tier 0 or Tier 1 diff on `dream/*` stays outside production `IrContext` until the operator runs Approve with the existing lab HMAC on `ExecuteTask`. Approve lands the patch and promotes it to Tier 2.

## DR-73. Hub background timer (`idle_jobs` and `idle_poke`)

Live on this branch. Separate from the `HostLoad` admission scheduler, which routes an active sub-agent request to the least busy worker. The timer stays off until `idle_jobs.enabled` is true.

### Execution scope

While Phase 1 runs with `node.mode: master` and `master_http` (DR-63), background timers run only on the configured hub. The same hooks can follow `coordinator_priority` after Phase 2 election. Background jobs read and write only public and shared channels, plus public or shared `free/…` channels for banter. They never read, trigger on, or replicate a private channel or a private worktree.

### Quiet-mesh detection

Idle work is opt-in on the configured hub. Target keys live under `idle_jobs` in `local.yaml`:

| Key | Default | Meaning |
| --- | --- | --- |
| `enabled` | `false` | The hub timer stays off until this is true |
| `idle_threshold_secs` | `1800` | Minimum operator inactivity on every known peer |
| `waking_hours` | `"08:00-23:00"` | Hub local timezone. Constrains randomized `idle_poke` only |
| `poke_min_secs` | `14400` | Lower jitter bound for `idle_poke` |
| `poke_max_secs` | `36000` | Upper jitter bound for `idle_poke` |
| `red_blue_repos` | `[]` | Bare repository names under `git.bare_repos_root`. Distinct from shared-channel membership |

A `cron_expr` job evaluates at its scheduled tick whenever the quiet-mesh gate holds. `idle_poke` also waits for `waking_hours`. Missing or stale telemetry fails closed.

1. **Zero hub activity:** `active_graphs == 0` and plain single-turn hub `inflight == 0`.
2. **Fresh peers idle:** Every known peer with a fresh heartbeat (`age <= 12s`) reports `!stalled` and `inflight == 0`.
3. **Mesh-wide operator inactivity:** Every node publishes `last_operator_activity_ms: Option<u64>` in `HostLoad`, refreshed on unsigned web UI composer and browsing, signed `actor_id` requests, `xmeshd cli`, and `xmeshd mcp`. A peer that reports `None` blocks idle firing. Otherwise `now - last_operator_activity_ms > idle_jobs.idle_threshold_secs` must hold on every known peer.
4. **Suspended versus partitioned peers (`age > 12s`):**
   - A missing operator clock blocks idle until the peer reports a valid clock or an operator runs `xmeshd peer release <node_id>`.
   - **Suspend entry:** On an OS sleep signal (`PrepareForSleep` or a sleep hook), the node quiesces local flights until `inflight == 0`, then publishes `suspended: true`, `inflight: 0`, and `!stalled`. If sleep is aborted, it publishes `suspended: false` and resumes heartbeats. A missed hook stays on the partition path.
   - **While suspended:** The hub treats a peer as overnight-safe only when that same last persisted frame reports `suspended == true`, `inflight == 0`, `!stalled`, and `now - last_operator_activity_ms > idle_jobs.idle_threshold_secs`. A `suspended: true` frame with `inflight > 0` or `stalled` stays fail-closed.
   - **Acked wake barrier:** On resume, the node gates chat, `xmeshd cli`, `xmeshd mcp`, local model admission, cloud streams, and private RoleGraph runs. The wake `HostLoad` commit stays exempt: `POST /api/internal/load` for a node with `master_http`, or local durable board persistence for the hub and a standalone daemon. The gate opens only after that fresh `suspended: false` frame is committed (`2xx` from the hub, or a durable local commit). A failed commit keeps admission gated.
   - **Unannounced stale heartbeat** (`age > 12s` and `suspended == false`) is a partition. The peer blocks idle until it reconnects with a fresh idle heartbeat (`age <= 12s`, `inflight == 0`, `!stalled`, `!suspended`) or an operator runs `xmeshd peer release <node_id>`.

### Durable peer registry

All registry operations (`boot_epoch`, startup and recovery load, and `POST /api/internal/load` persistence) use the hub primary database: `storage.primary_url` when it is configured, otherwise the primary local DB. SQLite fallback during a primary outage is a failed registry load. The hub keeps `registry_loaded = false`. `POST /api/internal/load` returns `503`, and the idle timer stays globally blocked, until a successful primary load.

The hub stores a monotonic `boot_epoch: u64`. At boot, while idle is disabled and load posts return `503`, it reads `clean_shutdown.stamp` if present, unlinks it, and `fsync`s the parent directory. If the stamp exists and unlink or directory `fsync` fails, startup aborts. Next it commits `new_epoch = stored_boot_epoch + 1` on the primary database. The prior run is clean only when the stamp was present with `stamp_epoch == stored_boot_epoch` and that commit succeeded. A failed commit sets `persist_fault_latched` and keeps startup fail-closed.

The hub persists every accepted `HostLoad` summary (`node_id`, `last_heartbeat_ms`, `inflight`, `stalled`, `suspended`, `last_operator_activity_ms`) on the primary database before returning `2xx`. A failed write for peer `P` returns an error, marks `P` fail-closed on the in-memory board, and writes `degraded_peers/<P>.flag` with file and directory `fsync`. If that marker write also fails, the hub sets `persist_fault_latched`, keeps idle blocked, and suppresses `clean_shutdown.stamp` on exit. Peer `P` stays fail-closed, unaffected by any other peer, until `P` itself commits a later durable `HostLoad` write (which removes only `P`'s marker) or receives `xmeshd peer release <P>`.

After a successful primary load, the hub applies this boot's cleanliness and any `degraded_peers/<P>.flag` markers, stripping persisted `suspended: true` globally on an unclean or recovered boot, or for peer `P` when only `P`'s marker exists. Affected peers enter the board fail-closed until they commit a fresh post-restart `HostLoad` frame or receive `xmeshd peer release <node_id>`. Only then does the hub set `registry_loaded = true`, open `POST /api/internal/load`, and enable the idle timer. A previously known peer whose persisted frame survived those checks stays tracked with its last state. That peer blocks idle until a fresh idle heartbeat or `xmeshd peer release`, unless the persisted frame already satisfied the safe-suspend rule.

On graceful shutdown the hub stops accepting and drains `POST /api/internal/load`, verifies `persist_fault_latched == false` and that no `degraded_peers/*.flag` remains, then writes and `fsync`s `clean_shutdown.stamp` containing `new_epoch` as the last durable act.

### Allowed workloads

- **Red/Blue audit:** A repository named in `idle_jobs.red_blue_repos`, under `git.bare_repos_root` and distinct from shared-channel membership. The hub creates an ephemeral `dream/*` worktree from that bare repo. It does not touch a node's local checkout. A coder writes a failing edge-case test (Tier 0). A reviewer or architect proposes a fix. `verify_command` fail-to-pass mints Tier 1. The morning summary waits for Approve.
- **Append-only consolidation:** Never overwrite, delete, or mutate an existing pin or operator-authored learned note. Write a new Tier 0 contradiction or duplicate digest for operator review.
- **`idle_banter`:** Post only into a public or shared `free/…` channel such as `free/lounge`. Never `#general`, and never a private `free/…` channel. Banter stays Tier 0. Autonomous fetch through `browse.searx_url` stays gated on research mode (DR-62).

## DR-74. Stage 2 graph, status, and tool traces

Live on this branch.

### Pipeline seats

The default graph still opens three steps: reviewer, coder, assistant. The panel gains `(+)` and `(-)` so a thread can run two distinct roles, such as coder then reviewer, or more distinct roles up to the five named roles. A role listed twice stays refused. `graph_pass` still walks every model on every step.

### Two-line status bar

Line 1 is the coordinator: its node id, priority, epoch, in-flight count, and that machine's hardware. Line 2 is the model assigned to the open chat, written as `[node/model]`, with that worker's stage, timers, context fill, token speeds, and the hardware of the machine running that model. A node UI reads those meters from the coordinator for a public or shared chat.

### Cumulative accepted diffs

A `debate` graph (`free` / `free/…`) still stops on unanimous consensus across every seat in the pass, or at the round cap. A `code` graph still stops as soon as any seat emits `VERDICT: CONSENSUS` with an empty `[OPEN_ISSUES]` list.

When a reviewer or architect emits `VERDICT: REJECT` and marks specific files or patches from earlier steps as accepted, the graph carries those patches in `[ACCEPTED_DIFFS]`. That block is kept ahead of older prose under `ir_char_budget`. Unresolved items stay in `[OPEN_ISSUES]`, so a later seat does not drop an accepted schema or declare consensus while issues remain.

### Seat admission backoff

Before `[WORKER_UNAVAILABLE: role=<role>]`, seat admission looks for an immediately eligible peer hosting one of the selected models assigned to that seat: `age <= 12s`, `!stalled`, `!suspended`, and `inflight < models.max_inflight`. If none is free, the hub polls for `seat_wait_timeout_secs` (default `45`) every `3s`, and only while at least one peer hosting a selected model for that seat is not suspended and is either fresh-busy (`age <= 12s` and at capacity) or transiently stale (`12s < age <= 30s`). An unselected model that only advertises the same role is never substituted. A suspended peer, or a peer stale beyond `30s`, does not keep the wait alive. Admission still succeeds only when a selected seat model meets full live eligibility. If that model then fails mid-step, the live single same-role reassignment onto another immediately eligible selected model still runs, with no second backoff, before `[WORKER_UNAVAILABLE]`.

`suspended` is a DR-73 field. Until that field exists, treat it as false.

### `allow_tools`

`models.model_sampling.<model>.allow_tools` defaults to `true`. The key is a full `provider/model` id or a bare model name, the same as the other `model_sampling` fields. `allow_tools: false` drops parsing and execution of model-emitted tool fences (`read`, `grep`, `agent`, and the other parsed fences).

A path the operator names in the prompt still resolves through the daemon's named-file lookup into `IrContext` before the model is called. That lookup does not need a model fence. The named-file budget stays 32,000 characters.

### Sub-agent reply trace

When a model with `allow_tools: true` delegates through an `agent` fence, the thread and `GET /api/events` record `subagent.completed` with the target `node/model`, line count, status, and a collapsible reply. The lead model still receives the same text as a tool result.

## SPEC. Behaviour now in the tree

1. Channel mode and trust tier as in DR-61. Live inference is `debate` for `free` / `free/…` and `code` otherwise.
2. A `code` graph stops early when any seat returns consensus with an empty open list. A `debate` graph stops on unanimous consensus or the round cap.
3. A node with `master_http` forwards a public or shared `POST /api/chat` to the hub `POST /api/internal/run-graph` and streams the hub events back. A private thread stays local.
4. `actors` rows, invite claim, revoke, lab-local `GET /api/actor/{actor_id}`, and actor-header verification when those headers are present.
5. `HostLoad` carries `coordinator_priority` and `coordinator_epoch`. A node with `master_http` follows the hub `GET /api/events` stream and re-emits those frames locally.
6. `xmesh-gate` binary: bearer check, scope check, claim proxy, internal-route deny, actor-header injection or native-header forward, SSE pass-through, and a short poll of `GET /api/actor/{actor_id}` that purges a revoked bearer.
7. Tests cover mode stop rules, actor sign/verify, invite claim, the lab-local actor read, gate allowlist, gate bearer purge, and public-chat delegation decision. They do not call a live model.

## SPEC. DR-72, DR-73, and DR-74 now in the tree

1. Optional nullable `context_entries.trust_tier`. `NULL` keeps DR-61 channel inference. Tier 0 rows, including exact `free`, stay out of production `IrContext` and preference export.
2. `POST /api/memory/promote` lifts a Tier 0 note. Approve is the only path that lifts a code diff to Tier 2.
3. Configured-hub idle timer, `idle_jobs` keys, `last_operator_activity_ms`, suspend announce, wake barrier, durable peer registry, `clean_shutdown.stamp`, and `degraded_peers/<P>.flag`. The timer stays off until `idle_jobs.enabled` is true.
4. Pipeline `(+)` / `(-)` seats, two-line status bar, `[ACCEPTED_DIFFS]`, seat backoff, `allow_tools: false`, and `subagent.completed`.
5. Tests for those rules do not call a live model. Implementation stays on `feature/20261225_xmas_refactor-stage2` until manual tests say the branch can land.

## SPEC. What this does not change

- HTTP and HTTPS stay on every lab node.
- Approve stays the write path.
- The daemon does not train and does not substitute a sibling model.
- Empty replies and a reply that is only `</think>` stay errors.
- No lab secrets, hostnames, or addresses go into this document or the tree.
