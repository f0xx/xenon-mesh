# Architecture v2

This record evolves the lab from a coding-only star into a mesh of identical daemons. Every machine still runs the same binary and the same schema. Human identity (`actor_id`) is separate from the machine that relays the request (`node_id`).

The drafts and the critic notes were reviewed against the live daemon. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so.

DR-80 isolated sandbox execution and DR-81 the unified tool registry are landed in [dr-80-81.md](dr-80-81.md). The review collisions in that record are closed. DR-82 one-time ephemeral scripts are landed in [dr-82.md](dr-82.md). The review collisions in that record are closed. DR-83 repository rules discovery is landed in [dr-83.md](dr-83.md). The review collisions in that record are closed. DR-84 autonomous patch audit is landed in [dr-84.md](dr-84.md). The review collisions in that record are closed. DR-85 token telemetry is landed in [dr-85.md](dr-85.md). The review collisions in that record are closed. DR-86 crontab tick is landed in [dr-86.md](dr-86.md). The review collisions in that record are closed. DR-87 optional knowledge base is landed in [dr-87.md](dr-87.md). The review collisions in that record are closed. Lab topology and the common debate sequence are in [lab-topology.md](lab-topology.md) and [debate-sequence.md](debate-sequence.md).

## Collisions closed in the DR-60 through DR-71 review

Reviewed against the live daemon, then landed on `feature/20261225_xmas_refactor-stage2-skin`. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so. The rows below are closed. They are not open contradictions.

| Item | Closed collision | Resolution now in the tree |
| --- | --- | --- |
| DR-62 `code` early stop on `CONSENSUS:` versus the earlier unanimous-stop rule | The previous phase stopped every graph only on unanimous consensus. The critic restores early stop for `code` and keeps unanimous stop for `debate` | A `code` graph stops as soon as any seat returns `CONSENSUS` with nothing left open, matching the live daemon. `debate` (`free` / `free/…`) stops only when every seat in the pass agreed, or when the round cap is hit |
| DR-62 `code` stop only on a reviewer or architect seat | An earlier critic note limited the `code` early stop to those two roles. The live daemon stops on any seat | Withdrawn. The current critic text matches the live any-seat stop |
| DR-63 delegate every RoleGraph, including a private laptop project | A private tree is not on the hub. Delegating it without a `TaskSnapshot` either leaks the tree or runs with no context | Phase 1 delegates public and shared threads, including their RoleGraphs. A private channel stays on the node that owns it. `TaskSnapshot` remains later work under DR-64 |
| DR-71 invite QR versus "the UI has no QR" | A login QR would be a login screen. An invite QR is a one-time claim payload | `xmeshd` still has no login screen and no QR login. `xmeshd actor invite` may print a one-time claim URL. The QR, if shown, is that invite, not a login |
| DR-71 bearer tokens and gateway-managed keys | Those are credentials. `xmeshd` stores no passwords and no web sessions | They live only on `xmesh-gate`. The gate vault stays outside the repo. Native clients keep the private key on the device. A thin PWA may let the gate hold a device key; that is a gate trust concentration, not an `xmeshd` login |
| DR-71 Keychain and Keystore inside this tree | Keychain and Keystore are OS client features | This tree ships the gate proxy, bearer auth, claim, scopes, route allowlist, and actor-header injection. Hardware keystores stay on the client |
| Password, QR/2FA login, `token_hash` | UI has no login. OS user is the boundary | Still rejected |
| DR-60 / DR-71 wrap every forwarded request in the machine MAC | Lab UI HTTP has no client MAC. Requiring one would break the local browser session | The gate forwards onto lab UI HTTP with no client machine MAC. `node_key` MAC stays on signed mesh and internal hops. A presented actor header must still verify |
| DR-71 native device key never leaves the phone, and the gate still injects an actor signature | The gate cannot sign with a private key it does not hold | Thin PWA: the gate signs with the vault device key. Native client: the client signs, and the gate forwards those headers unchanged after the bearer check |
| DR-71 "instant" revocation across the gate and every node | Actor rows replicate on the next `SyncEnvelope`. The gate vault is a separate token map | Revoke takes effect on the writing node at once, with no restart. Peers learn it on the next sync. The gate then purges the matching bearer |
| DR-71 gate learns revocation from `SyncEnvelope` | `xmesh-gate` is a reverse proxy. It is not a `ClusterService` peer and does not receive `SyncEnvelope` | Peers replicate `actors.revoked` on the next sync. The gate polls the upstream actor row and purges the matching bearer. The gate does not join the mesh as a sync node |
| DR-71 "signed revocation tombstone" | Live revoke sets `actors.revoked` and replicates that row. It does not write a new actor signature | Revoke sets `actors.revoked`. That row is the tombstone |
| DR-71 gate poll of the upstream actor row | There is no HTTP route that returns one actor. Invite, claim, and revoke are write routes. `SyncEnvelope` carries actors between daemons only | `GET /api/actor/{actor_id}` is the lab-local read. The gate allowlist excludes it |
| DR-71 gate poll "on that same cycle" | The gate has no `SyncEnvelope` clock. Peer sync is a daemon push, not a gate timer | The gate polls on its own short interval and purges once the upstream row reports `revoked` |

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

A node delegates a public or shared chat by forwarding the live `POST /api/chat` body to the hub `POST /api/internal/run-graph`. That body carries the channel, thread, prompt, model, and pipeline. The hub builds IR context from its local bare repo. A private local project stays local. A later `TaskSnapshot` capsule is still specified and is not in the tree.

## DR-65. Compaction and rollback

The coordinator owns compaction. Round 0 is never evicted. Today's rolling state already keeps the latest patch, the previous delta, and the open issues.

## DR-66. Idle scheduler

Background work runs only on the configured hub, and only when the mesh is quiet. DR-73 is the timer, quiet-mesh rule, and durable peer registry for that work. The timer stays off until `idle_jobs.enabled` is true.

## DR-67. Background workloads

Background jobs never apply patches to working branches and never invoke model training inside `xmeshd`. Autonomous outputs land in ephemeral `dream/*` branches and Tier 0 or Tier 1 rows. Human Approve remains mandatory before any diff touches a live branch. DR-73 names the allowed workloads. DR-72 keeps those outputs out of production retrieval until Approve or a note promotion.

## DR-68. Event stream

`GET /api/events` is a multiplexed SSE stream. A node that delegated a public run also reads the hub stream and re-emits those frames locally.

## DR-69. Versioned artifacts

Specified, not landed. The side panel inspects a diff. Approve stays the only write path for a diff. A versioned artifact panel is later work.

## DR-70. Debate and identity controls

Promote is live as `POST /api/memory/promote`. Manual handoff is live as coordinator transit. The status bar shows the coordinator. A dedicated extend control stays specified. The thread already carries its own round cap.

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

The default graph still opens three steps: reviewer, coder, assistant. The panel gains `(+)` and `(-)` so a thread can run two distinct roles, such as coder then reviewer, or more distinct roles up to the five named roles. A role listed twice stays refused. The same model may sit in more than one role. `graph_pass` still walks every model on every step.

### Two-line status bar

Line 1 is the coordinator: its node id, priority, epoch, in-flight count, and that machine's hardware. Line 2 is the model assigned to the open chat, written as `[node/model]`, with that worker's stage, timers, context fill, token speeds, and the hardware of the machine running that model. A node UI reads those meters from the coordinator for a public or shared chat. Pulse meters update as stream events arrive, even when the browser SSE reader is behind. When the turn ends, the timer freezes at the finished duration.

### Cumulative accepted diffs

A `debate` graph (`free` / `free/…`) still stops on unanimous consensus across every seat in the pass, or at the round cap. A `code` graph still stops as soon as any seat emits `VERDICT: CONSENSUS` with an empty `[OPEN_ISSUES]` list.

When a reviewer or architect emits `VERDICT: REJECT` and marks specific files or patches from earlier steps as accepted, the graph carries those patches in `[ACCEPTED_DIFFS]`. That block is kept ahead of older prose under `ir_char_budget`. Unresolved items stay in `[OPEN_ISSUES]`, so a later seat does not drop an accepted schema or declare consensus while issues remain.

### Seat admission backoff

Before `[WORKER_UNAVAILABLE: role=<role>]`, seat admission looks for an immediately eligible peer hosting one of the selected models assigned to that seat: `age <= 12s`, `!stalled`, `!suspended`, and `inflight < models.max_inflight`. If none is free, the hub polls for `seat_wait_timeout_secs` (default `45`) every `3s`, and only while at least one peer hosting a selected model for that seat is not suspended and is either fresh-busy (`age <= 12s` and at capacity) or transiently stale (`12s < age <= 30s`). An unselected model that only advertises the same role is never substituted. A suspended peer, or a peer stale beyond `30s`, does not keep the wait alive. Admission still succeeds only when a selected seat model meets full live eligibility. If that model then fails mid-step, the live single same-role reassignment onto another immediately eligible selected model still runs, with no second backoff, before `[WORKER_UNAVAILABLE]`.

`suspended` is a live DR-73 field on `HostLoad`.

### `allow_tools`

`models.model_sampling.<model>.allow_tools` defaults to `true`. The key is a full `provider/model` id or a bare model name, the same as the other `model_sampling` fields. `allow_tools: false` drops parsing and execution of model-emitted tool fences (`read`, `grep`, `agent`, and the other parsed fences).

`models.sampling.sandbox_tools` and the same key under `model_sampling` control sandbox `check`, `exec`, and `run_script`. Unset means on for a local or mesh-peer model of any role, and off for a cloud provider. The chat **tools** checkbox defaults to on for local models and is hidden when every selected model is cloud. Config `sandbox_tools: true` is the way to enable those tools on a cloud provider.

A path the operator names in the prompt still resolves through the daemon's named-file lookup into `IrContext` before the model is called. That lookup does not need a model fence. The named-file budget stays 32,000 characters. DR-77 shrinks that slice when the derived prompt budget cannot hold it.

### Sub-agent reply trace

When a model with `allow_tools: true` delegates through an `agent` fence, the thread and `GET /api/events` record `subagent.completed` with the target `node/model`, line count, status, and a collapsible reply. The lead model still receives the same text as a tool result.

## Collisions closed in the tool-loop review

Implemented on `feature/20261226_agent-tools`. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so. The rows below are closed. They are not open contradictions.

| Item | Closed collision | Resolution now in the tree |
| --- | --- | --- |
| Provider key `model` | The live provider field is `chat_model`. `models` is the extra-name list | New knobs sit on the existing provider map. The model name stays `chat_model` |
| Top-level `providers:` | Providers live under `models.providers` | The template is a `models.providers` entry |
| Root `reasoning_effort` | `sampling.reasoning_effort` already exists. The chat effort menu overrides it | Do not add a second key. Set `sampling.reasoning_effort` |
| `tool_protocol: off` and `allow_tools: false` | Two switches for one behaviour | `allow_tools: false` still wins. `tool_protocol: off` means the same thing for that provider or model |
| `request_timeout_s` | `timeout_secs` already exists. It is the idle gap between stream chunks, default 300. Hermes uses 900 | Keep `timeout_secs`. A new total wall clock is optional and must default to at least that idle limit. 120 seconds is too short for a thinking reply after a long prefill |
| `turn_char_budget: 90000` as a global default | Local IR budget is 12,000 characters. Named-file reads stay 32,000. One OpenAI-compatible test server advertises a 52,224-token window. Other lab servers still run an 8,192-token window | The budget is per provider or model. DR-77 derives `flight_chars` and `pulse.window_tokens` from the effective window. 90,000 characters is a candidate ceiling only when that formula can hold it |
| `read_max_chars: 12000` | IR `read_range` still caps a named-file or IR span at 32,000. Named-file `IrContext` stays 32,000 | A tool read uses `read_max_chars`, default 12,000, including a worktree `read_file`. Named-file lookup stays 32,000 when `prompt_chars` can hold it, and shrinks to the remaining prompt budget on a smaller window |
| `tool_remote_timeout_s: 15` | Code RAG waits 60 seconds. The daemon MCP route waits 120. Web fetch waits 20. Hub lookup waits 25 | Default remote tool timeout stays 60 seconds. An operator may lower it per provider |
| `status_poll_path: "/api/status"` | This daemon already serves `GET /api/status` as indexer progress | Empty means do not poll. A set path is joined to that provider's origin, never to this daemon's UI port. The poll never replaces `GET /api/pulse` |
| Backend `cached_tokens` copied into the chat cache meter | On the observed test server the idle status document reported a large `cached_tokens` while `conversation_caches` was 0 and `prefix_cache_active` was false | Treat backend counters as backend telemetry until a live generation shows they track the open request. Chat `cache_hit` stays on the stream usage block |
| Capability cache keyed by `base_url` | One origin serves many model ids | Key is `(provider_id, model_id, api_kind)` |
| Store every `role: tool` body in the shared thread | Debate seats and the journal would carry file bodies into the next prompt | Tool bodies stay in the seat-turn flight. The thread stores the final reply and the short tool trace |
| Depend on a backend `/api/status` for the heartbeat | Many providers publish no such route. This daemon's `/api/status` is the indexer | Step counters and `StreamEvent::Meter` stay the baseline. A provider poll is extra |
| DR-21 lookup count | An earlier DR-21 sentence said four lookups | The live loop runs at most 6 lookups per step and 8 follow-up calls. DR-75 keeps those defaults |
| Catalog window as `model_windows` keyed by bare model name | The same model name on two hosts is two catalog ids. A side map can drift from `models[]` | Each `models[]` entry carries optional `context_window` for that entry's `id` |

## DR-75. In-daemon tool loop

The daemon already runs a fence loop. A reply that ends with a `read`, `grep`, `list_files`, `web`, `fetch`, `rag`, or `agent` fence is executed, and the bodies return as a `user` turn. An XML tool call such as `<tool_call><function=grep>` is the same request. Native OpenAI `tool_calls` become a second dialect of that same loop. After a tool round, a reply with no visible answer is not stored as the finished text. The daemon asks once more, and if that reply is still empty it stores the tool trace and the tool results. The external agent middleware is not required for a model that can emit either dialect.

`tool_protocol` is `auto`, `native`, `fence`, or `off`. Unset means `auto`.

- `off` sends no `tools` field and runs no fence. `allow_tools: false` forces this.
- `fence` keeps today's loop.
- `native` sends `tools` and expects `tool_calls`. A tool-field 400 or 422 falls back once to `fence` for that request and caches `fence`.
- `auto` sends `tools` on the real user request while the capability is unknown. The original system text, turns, and user message stay intact if that attempt fails. A separate probe request is not used.

Capability signals:

- HTTP 200 with `tool_calls` or `finish_reason=tool_calls` caches `native`.
- HTTP 200 with no `tool_calls` and a tool fence executes the fence. Cache `fence` only after that happens on a request that offered `tools`.
- HTTP 200 with no `tool_calls` and no fence leaves the row unknown.
- HTTP 400 or 422 whose body names `tools`, `tool_choice`, or `function` caches `fence` and retries the same messages without `tools`.
- HTTP 400 whose body names context length forces one eviction step on the flight and retries the same request. The capability row stays.

The cache key is `(provider_id, model_id, api_kind)`. The cache lives in memory. A `fence` row expires after `tool_probe_ttl_s` (default 300) so a server upgrade can be noticed. The generation bumps when the provider model list changes, when `allow_tools` or `tool_protocol` changes, and when a cached `native` model later returns a tool-field 400.

`tool_protocol: native` on a Gemini or script provider is rejected at config validation. Those providers stay on fences and never receive an OpenAI `tools` field.

Ollama stays on fences even under `auto` until an assembler accumulates `message.tool_calls` across every streamed chunk until `done`. That includes a provider whose URL uses port 11434 and is therefore called on `/api/chat` even when `kind` is `openai`. Assembler selection follows the API kind actually used. When that assembler exists, it produces the same `ToolCall` list as the OpenAI SSE assembler.

A finished stream with empty content and a non-empty `tool_calls` list is a tool step. Empty content and empty tool calls stay an error. A partial arguments string executes nothing. Native `tool_calls` win over a fence that appears only in the thought. `lift_thought_fences` defaults to true and lifts a thought fence only when native `tool_calls` are empty. When the flag is false, the OpenAI SSE reader leaves the thought fence in the thought. Each native tool result is the matching lookup body. The pinned `tree` line is attached to that body and is not itself a tool result.

Defaults that match the live loop: `tool_rounds_max` 8, `tool_calls_per_round` 6, two sub-agents. After a tool round, a short reply that only promises more reading, with no native call and no fence, gets another follow-up instead of being stored as the finished answer. After the second follow-up, a native tool result also asks the model to write the finished answer when no further file is required. When the round cap is reached and the reply is still unfinished, the daemon makes one last call with tools off and asks for the answer from the results already in the thread. If that call still has no answer, the daemon stores the trace and `[lookup stopped]`.

## DR-76. Tool backend

One backend serves a channel, a thread, one resolved tree oid, and the remaining character budget. Each git read opens its own repository handle inside a blocking task and drops it before the next await. The handle is not stored in process state.

A tool round resolves the chat branch once and pins that tree oid. Bare-repo reads in that round use the pinned oid. A later round may see a newer tree. The result records the tree oid. When the chat has a worktree for that branch, the round reads the worktree, because that checkout can hold edits the bare tree does not. An IR span is a hint. If a pinned tree oid is present, the backend reads that tree instead of the cached span.

Path rules: refuse empty paths, absolute paths, and `..`. A git path is a repo-relative blob path and stays lexical. A blob with a NUL in the first 8 KiB returns `binary file, not shown`. A single line longer than the byte cap is cut on a character boundary.

### Prerequisite gate

These three fixes land before the native loop.

- A shared byte-holdback HTTP stream reader holds 1 to 3 trailing incomplete UTF-8 bytes across chunks on every chunk-decoded stream: `remote.rs`, the CLI chat reader, and the node followers of hub `/api/chat` and `/api/events`. The hub `/api/internal/complete` reader already keeps raw bytes until a newline. An incomplete tail at EOF becomes `\u{FFFD}`.
- `browse::format_line_slice` truncates an oversized first line on a UTF-8 character boundary within the byte cap. The line prefix and the truncation marker count inside that cap.
- `sandbox::read_file` and `sandbox::grep_tree` canonicalize the worktree root and each target or directory entry before the prefix check, and refuse a symlink that leaves the tree. A missing worktree path is refused. The open uses the canonical path. Bare-repo paths stay lexical repo-relative blob paths.

Search results carry a kind the model can see:

1. `symbol_search` reads the IR symbol table and path names.
2. `text_search` walks the tree or the bare repo. `rg` or `ag` may accelerate the walk. The walk remains when those programs are absent. Caps stay 40 hits, 250 files on a bare repo, 400 files on a worktree. Bytes read per file are capped, and a binary file is skipped.
3. `semantic_search` calls MCP `search_code` when `mcp.code_rag_url` is set. The result header says the hits are nearest chunks. The hub calls `search_code` only for a project the indexer already holds. It does not ask the indexer to index `git.bare_repos_root`. One timeout returns `semantic search unavailable` and the loop continues on symbol and text search.

A private channel read stays on the owning node. A coordinator loop for a public channel reads the hub bare repo at the task `git_ref`. The node that delegated that chat does not run the same tools locally.

Local tools (`read_range`, `text_search`, `symbol_search`) use `tool_local_timeout_s` (default 5). Remote tools (MCP, web, hub proxy) use `tool_remote_timeout_s` (default 60). A tool timeout becomes a tool error string. Cancel is checked before each tool call inside a round and drops an in-flight remote request.

## DR-77. Turn budget and eviction

Two stores stay separate.

- The flight is the message list for the current seat turn. Native mode uses assistant `tool_calls` plus one `tool` message per `tool_call_id`. Fence mode keeps the `Tool results:` user turn.
- The thread stores the human prompt, the seat's final text, and a tool trace: tool name, path or query, line count, tree oid. File bodies stay out of the thread.

Effective window and hard character gate:

- `discovered_window` is the smallest positive value among that model's `context_window`, `context_length`, and `max_model_len` from `/v1/models`.
- If `/v1/models` published no window and `sampling.num_ctx` is unset, status `max_seq` is the fallback discovered window.
- If `discovered_window` is present and `sampling.num_ctx > 0`, `window = num_ctx.min(discovered_window)`.
- If `discovered_window` is present and `num_ctx` is unset, `window = discovered_window`.
- If `discovered_window` is absent and `num_ctx > 0`, `window = num_ctx`.
- If every source is absent, `window = pulse::window_for(model)`. `window_for` is 65,536 when the model name contains `gemini`, else 8,192.
- `max_tokens` is the overlaid `sampling.max_tokens` after provider, `model_sampling`, and the chat override. When that value is unset, the completion request uses the unused part of the effective window, at least 256 tokens. Gemini thinking still sets 8,192 when that value is unset and no window was applied.
- `raw_reserve = max_tokens` when `max_tokens > 0`, else `window / 4`.
- `reserve = raw_reserve.clamp(256, window / 2)` when `window >= 512`. When `window < 512`, `reserve = window / 2`.
- `prompt_chars = (window - reserve) * 3`.
- `flight_chars = prompt_chars - chars(system) - chars(history)`, saturating at 0. `system` includes the IR slice and any named-file text already attached to the first call.
- Status-bar estimates keep 4 characters per token.
- If `flight_chars` is smaller than one tool read, shrink the initial IR slice before the first call. Named-file text shrinks with that slice when it would otherwise exceed the remaining prompt budget.
- A non-zero `turn_char_budget` caps `flight_chars` and is still clamped by this formula.

Model discovery records `context_window`, `context_length`, and `max_model_len` beside each `provider/model` id. Discovery runs at startup and again when the provider model list changes, so a swapped model does not keep the previous window.

`GET /api/config` already returns `models[]` objects with `id`, `provider`, `host`, `model`, `label`, `kind`, `coding_rank`, and `proxied`. Each entry gains optional `context_window`, an unsigned 32-bit discovered window for that `id`. The field is omitted when discovery found no window. A node that merges the hub catalog copies the field with the model entry. An older peer that omits the field still parses. The owning node publishes each exported id's discovered window in `HostLoad.exported_windows`. A hub or neighbour catalog row copies that window onto `models[].context_window`. An older peer that omits the map still parses, and the row then leaves the field unset.

The catalog value is `discovered_window`, not the effective window. The daemon still applies the formula above, including `num_ctx`, before it sets `pulse.window_tokens`. A public or shared chat on a node reads those pulse meters from the coordinator. A separate `model_windows` map is not used.

Eviction runs on the flight only. Round 0, the system text, and the original user task stay. A tool group is the assistant message with `tool_calls` plus every following `tool` message whose id is in that assistant message. Evict a whole group or stub every body in it. A stub keeps the same `tool_call_id` and records path, range, and content hash.

The stable prefix is system text, the task, round-0 context, and one digest of evicted groups. New groups append after that prefix. The digest is rewritten only when the flight would exceed the budget. Oldest completed group first, digest second, stop the loop third. The newest tool group stays readable: if it alone exceeds the budget, its bodies are truncated and kept. No model call decides what to drop.

A ledger lives for the seat turn and records `(tool, path, start, end, content_hash)` plus the body. The daemon looks up that key before it opens a file, an IR span, a worktree path, a git blob, or a sandbox command. A `read` hit returns the stub immediately. An `exec` or `run_script` hit returns the previous body, so a repeated command still shows stdout after eviction. Line ranges apply only to `read`. A miss reads the body and then records the row. The ledger survives eviction of the body.

When a tool follow-up round returns empty, the stored reply keeps the tool pages. After the lookup round cap, the final prompt includes those pages if the flight only has stubs.

A debate seat's next speaker receives the rolling patch state. It does not receive the previous seat's tool bodies. A seat that ends with only tool calls has not finished. Journal progress time updates during a tool step. A tool step does not open a new journal attempt.

## DR-78. Provider telemetry

`GET /api/pulse` and `StreamEvent::Meter` stay the chat meters. `GET /api/status` on this daemon stays indexer progress. Tool progress is `StreamEvent::Status` with `tool step N/M` and the tool name, drawn on the worker line of the two-line status bar.

When `status_poll_path` is set, the daemon may `GET` that path on the provider origin while a reply from that provider is in flight, and once at the end. If the model is exported by another node, the coordinator asks that node at `GET /api/internal/backend-status?model=&local=1`. The owning node polls its own provider. The gate does not expose this route. The poll is optional. A failure leaves the stream meters unchanged. The poll interval is at least one second. The daemon copies only numeric and short label fields it understands: loaded model id, advertised window, KV size, decode tokens per second, busy slots, waiting requests, effort, and GPU memory used and total. It does not copy process ids, listen ports, cache file paths, or raw backend documents into the thread, the audit log, or the repo.

`pulse.window_tokens` uses the DR-77 effective window. Chat `prefill_tps` and `gen_tps` still prefer the stream usage block. Backend fields stay labeled worker indicators. They never write `cache_hit`.

`gen_tps` may use backend `last_decode_tok_s` only when the stream sent no usage block, the current request has emitted at least one token, and `busy_slots > 0` was observed during this request. Idle `last_decode_tok_s` is never copied into `gen_tps`. `prefill_tps` stays empty when the stream sent no usage block.

The manual enablement test runs after the code lands, against a local OpenAI-compatible server with one slot and a window above 32k tokens. `turn_char_budget` and `status_poll_path` live in local config. The test checks:

1. Native `tool_calls` are accepted when `tools` are in the request.
2. Thought fences are ignored when native `tool_calls` exist.
3. No HTTP 400 across multi-step reads under the derived `flight_chars` gate.
4. Backend labels are visible, `cache_hit` is driven solely by stream usage, and idle `last_decode_tok_s` is not shown as `gen_tps` before the first token.

## DR-79. Provider knobs

These keys let a lab change the loop without rebuilding `xmeshd`. Existing keys keep their current names.

On `models.providers[]`, and overridable in `models.model_sampling`:

| Key | Default | Meaning |
| --- | --- | --- |
| `tool_protocol` | `auto` | `auto`, `native`, `fence`, or `off` |
| `tool_probe_ttl_s` | `300` | Seconds before a cached `fence` row is probed again |
| `turn_char_budget` | `0` | `0` derives `flight_chars` from DR-77. A set value is a ceiling, still clamped by that formula |
| `read_max_chars` | `12000` | Cap for one tool read. Named-file `IrContext` stays 32,000 when the prompt budget can hold it |
| `tool_rounds_max` | `8` | Follow-up model calls in one reply |
| `tool_calls_per_round` | `6` | Lookups executed from one model step |
| `tool_local_timeout_s` | `5` | Local read and search |
| `tool_remote_timeout_s` | `60` | MCP, web, and hub proxy |
| `lift_thought_fences` | `true` | Lift a thought fence when native `tool_calls` are empty |
| `status_poll_path` | empty | Provider path for optional telemetry. Empty does not poll |
| `exported` | `false` | Advertise this provider through the owning node's daemon. A loopback OpenAI provider is exported even when this is unset |

`timeout_secs`, `chat_model`, `allow_tools`, `num_ctx`, `ir_char_budget`, and `sampling.reasoning_effort` stay as they are. `coding_bias` stays false on cloud providers and on the small assistant models. A loopback OpenAI model such as `fermion/neutrino-2` keeps that catalog id. Other nodes discover it from the owning node's load report and call that node's daemon.

## SPEC. DR-75 through DR-79 now in the tree

1. The DR-76 prerequisite gate lands first: shared UTF-8 holdback, long-line truncation, and worktree canonicalization.
2. Native `tool_calls` and the existing fence loop share one in-daemon cycle. Capability is cached per provider, model, and API kind. Fallback keeps the original user message. Gemini and script reject `native`. Ollama stays on fences until its assembler reads every chunk. A tool call whose arguments were cut off is kept, and the next round receives a retryable tool error instead of `[ERROR] empty reply`. A length stop with no text and no tool call is `[ERROR] generation hit the length cap`.
3. `ToolBackend` reads one tree oid per round, labels `symbol`, `text`, and `semantic` hits, and treats MCP failure as a tool error.
4. Tool bodies stay in the seat-turn flight. Eviction stubs or drops whole tool groups and preserves every kept `tool_call_id`. A ledger stops a repeated read of the same range. `flight_chars` follows the DR-77 formula.
5. Optional provider status poll joins `status_poll_path` to the provider origin. This daemon's `GET /api/status` stays the indexer. Pulse stays `GET /api/pulse`. Backend `last_decode_tok_s` does not fill `gen_tps` while idle.
6. The DR-79 knobs and provider `exported` are the new config keys. Existing timeout, sampling, and `allow_tools` keys stay. Discovery stores each model's window. `GET /api/config` `models[].context_window` carries that discovered window to nodes, including a neighbour-exported row whose owning node published `HostLoad.exported_windows`. When `max_tokens` is unset, the completion request uses the unused part of that window.
7. Tests for these rules do not call a live model. The later manual test is the four-point DR-78 check.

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
5. Tests for those rules do not call a live model. The rules are live on this branch.

## SPEC. What this does not change

- HTTP and HTTPS stay on every lab node.
- Approve stays the write path.
- The daemon does not train and does not substitute a sibling model.
- Empty replies and a reply that is only `</think>` stay errors.
- `GET /api/status` on this daemon stays indexer progress.
- Named-file `IrContext` stays 32,000 characters when the DR-77 prompt budget can hold it.
- DR-80 and DR-81 are landed in [dr-80-81.md](dr-80-81.md).
- DR-82 is landed in [dr-82.md](dr-82.md).
- DR-83 is landed in [dr-83.md](dr-83.md).
- DR-84 is landed in [dr-84.md](dr-84.md). The review collisions in that record are closed.
- DR-85 is landed in [dr-85.md](dr-85.md). The review collisions in that record are closed.
- DR-86 is landed in [dr-86.md](dr-86.md). The review collisions in that record are closed.
- DR-87 is landed in [dr-87.md](dr-87.md). The review collisions in that record are closed.
- No lab secrets, hostnames, or addresses go into this document or the tree.
