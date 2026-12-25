# Architecture v2

This record evolves the lab from a coding-only star into a mesh of identical daemons. Every machine still runs the same binary and the same schema. Human identity (`actor_id`) is separate from the machine that relays the request (`node_id`). The current hub remains the default execution coordinator until a later phase moves graph runs.

The drafts in the working tree were reviewed against the live daemon. Where a draft collided with a standing lab rule, this record keeps the standing rule and says so.

## Collisions resolved before implementation

| Draft | Collision | Resolution |
| --- | --- | --- |
| Email, password, QR, and 2FA login | The UI has no login. The practical boundary is the OS user that runs the daemon, plus the lab HMAC and node keys | Rejected. Actor identity is an Ed25519 key. An unsigned local UI session falls back to `actor_id = node_id` |
| A permanent hub that owns every public graph | Closing a laptop should not stop a public debate, but the lab today still has `node.mode: master` and `master_http` | Phase 1 keeps the configured hub as coordinator. `node.coordinator_priority` is advertised so a later phase can elect without rewriting config from scratch |
| Overnight jobs that apply code | Approve stays manual. The daemon does not train | Background work, when it lands, writes only `dream/*` branches and Tier 0 or Tier 1 rows. Morning Approve is still required |
| Mutual TLS as a prerequisite | Certificates are not installed on this lab | Mesh HTTP stays on the UI ports until TLS files exist, same as today |
| Debate mode that never stops early | A graph that always burns the round cap wastes the lab. A single architect `CONSENSUS` also ended debates while other seats had rejected | A role graph ends only when every seat in the current pass agreed, or when the round cap is hit. Debate mode does not extract a patch |
| Password `actors.token_hash` | Conflicts with the Ed25519 actor model and with "no user accounts" | Not implemented |

Phase 1, on `feature/20261225_xmas_refactor`, implements ChannelMode, trust-tier filtering of preference export, the multiplexed event stream, coordinator-priority advertisement, debate-graph stop and bubble rules, and think-tag cleanup. Actor signing, graph handoff, overnight workloads, versioned artifacts, and debate extend stay specified here and are not in this phase.

## DR-60. Actor vs. node

Hardware and people are different rows.

- `node_id` authenticates the machine with `node.node_key_path` and the transport MAC in [security.md](security.md).
- `actor_id` is `blake3(pubkey)` of an Ed25519 key the operator holds. The private key stays in the browser or in `~/.config/xmeshd/actor.key`. It is never sent to a node.
- Mutating calls will carry `x-xmesh-actor` and `x-xmesh-actor-sig`. The relaying node still wraps the request with its machine MAC.
- A request with no actor headers keeps today's behaviour: the author is the node id or the alias. That fallback is required so a lab can roll keys after the binary is up.

The `actors` table (`actor_id`, `pubkey`, `display_name`, `added_by_sig`) is specified for every node's database and for `SyncEnvelope` replication. Phase 1 does not add the table. Until it exists, `actor_id` is the node id.

## DR-61. Trust tiers

Autonomous night runs, `free/` debates, and unverified model text must not enter production retrieval or LoRA export.

| Tier | Name | What it is |
| --- | --- | --- |
| 0 | Dream / speculative | `free/` debates, idle banter, unverified background notes |
| 1 | Empirically verified | A change backed by `verify_command` going from fail to pass on a `dream/*` branch |
| 2 | Human approved | A signed Approve, or an operator promotion |
| 3 | Axiomatic | Lab invariants a background job cannot rewrite |

Phase 1 infers the tier from the channel: a `free/` channel is Tier 0. Preference export for a Tier 0 channel returns no pairs. Promotion to Tier 2 is specified in DR-70 and is not in this phase. Learned notes and exemplars on a code channel stay on the path in [adaptation.md](adaptation.md).

## DR-62. Channel mode

A channel has a mode: `code`, `debate`, `research`, or `ops`.

| Mode | How it is chosen | What changes |
| --- | --- | --- |
| `code` | Default for a project channel | Semantic IR, `### CRITIQUE` / `### PATCH` / `### VERDICT`, hunk alignment, Approve |
| `debate` | Channel name `free` or `free/…` | No patch extraction, no hunk alignment. The graph still runs seat by seat |
| `research` | Reserved | Web search and a report artifact. Not in phase 1 |
| `ops` | Reserved | Bounded sub-agent diagnostics. Not in phase 1 |

A role graph, in every mode, ends only in two cases: the round cap is reached, or every seat in the current pass returned consensus and the open list is empty. One architect consensus does not skip the remaining seats and does not end the debate by itself. A reject keeps the graph going.

Each round writes a new stored message per seat. The page opens a new bubble for that seat in that round. It does not reuse the previous round's card.

## DR-63. Coordinator priority and graph handoff

Every daemon may declare `node.coordinator_priority` (0–100). Unset means 100 on `mode: master` and 10 on `mode: node`. Zero means this machine never coordinates for the mesh. A standalone install with no hub coordinates itself.

The live, non-stalled node with the highest `(coordinator_priority, node_id)` is the execution coordinator. Heartbeats stay on the existing 4-second load report. A lease older than 12 seconds is stale, same as today's scheduler.

Phase 1 advertises the priority on `/api/config` and shows the local node as coordinator on the status bar. Delegation of `POST /api/internal/run-graph`, `coordinator_epoch`, freeze, and `GraphSnapshot` resume from `(round, seat_index)` are specified and not implemented in this phase. A snapshot hop counter capped at 3, and a refusal to re-accept a snapshot this node already failed at the same seat, belong to that later phase.

Until handoff lands, a public graph still runs on the daemon that received `POST /api/chat`, which is today's behaviour.

## DR-64. TaskEnvelope and TaskSnapshot

A delegated task is signed by the initiating actor and wrapped by the sending node's MAC.

- Shared repository under `git.bare_repos_root`: the initiator sends `{ task_id, actor_id, actor_sig, channel, thread, git_ref, query, pipeline }`. The coordinator builds IR context from its local bare repo.
- Private local project: the initiator packs a `TaskSnapshot` (compressed IR slice, local diff, pins and learned notes). The coordinator holds that capsule as Tier 0 for that actor and queues the result for the actor to pull.

Phase 1 does not add these routes.

## DR-65. Compaction and rollback

The coordinator owns compaction. Round 0 (prompt, pins, seed IR) is never evicted. Later diffs fold into one cumulative diff against that anchor when the window fills. A repeated patch hash, a stagnant open list, or degrading hunk alignment rolls back to the last healthy checkpoint and records a dead end.

Today's rolling debate state already keeps the latest patch, the previous delta, and the open issues. The cumulative fold and the rollback checkpoint are specified and not in phase 1.

## DR-66. Idle scheduler

Background work runs only on the active coordinator, and only when no graph is running, no worker is in flight, and the last actor activity is older than the idle threshold, inside configured waking hours. Cron expressions stay available beside a randomised idle poke.

Phase 1 does not start background jobs.

## DR-67. Background workloads

When the scheduler exists, it may run a Red/Blue audit, a small evolutionary search, sleep-time note consolidation, or idle banter into a lounge channel. Red/Blue and evolutionary search stay on `dream/*` branches. A finding becomes Tier 1 only after `verify_command` exits 0. Banter is Tier 0. Nothing is applied to a working tree without Approve.

The daemon still does not train.

## DR-68. Event stream

`GET /api/events` is a multiplexed SSE stream backed by an in-process broadcast bus. Frames are JSON objects with `event_seq`, `kind`, and a payload. Kinds used in phase 1: `message.created`, `pulse.updated`, `debate.round`. Later kinds: `coordinator.changed`, `artifact.updated`, `node.telemetry`, `idle.poke`.

`Last-Event-ID` replays missed frames from the in-memory journal, then continues live. A node that is not the coordinator still serves its local stream. Bridging the coordinator's stream is a later phase. Existing `/api/pulse` polling stays, so an older page keeps working.

## DR-69. Versioned artifacts

The side panel will hold a versioned artifact: `diff`, `markdown`, `diagram`, `code`, or `table`. Models will emit `artifact:<kind>` fences. Approve stays the only write path for a diff.

Phase 1 leaves the current diff inspector in place.

## DR-70. Debate and identity controls

- `POST /api/pipeline/extend` adds rounds to a running or capped graph without resetting rolling state.
- Promote moves a Tier 0 row to Tier 2 under the operator's actor signature.
- The status bar shows the coordinator. Manual handoff is a later control.
- Desktop notifications fire when a delegated graph finishes.

Phase 1 shows the local coordinator label. Extend, promote, and handoff are not in this phase.

## SPEC. Phase 1 behaviour

1. `roles::channel_mode(name)` returns `debate` for `free` and `free/…`, otherwise `code`.
2. `roles::trust_tier(name)` returns 0 for a debate channel and 2 for any other channel's stored operator-facing rows. Export uses that tier.
3. `compact_reply` reads the verdict from the `### VERDICT` section. The first of `CONSENSUS` or `REJECT` wins. A later mention of the other word does not override it. `CONSENSUS` and `REJECT` count with or without a trailing colon, and with surrounding markdown.
4. `graph_next` always advances to the next seat. It does not stop because the seat that just spoke was an architect. After the last seat of a pass, the graph stops only when every seat in that pass was consensus and the open list is empty. Otherwise the next round starts at the first seat, until the round cap.
5. Debate mode clears any extracted patch before the rolling state folds the reply, and skips hunk alignment.
6. The chat page keys a live card by `model` and debate round. A new round allocates a new bubble. After `saved`, history reload still draws one bubble per stored sequence.
7. `strip_think` removes paired `<think>…</think>` blocks and leftover `<think>` or `</think>` tags. The stored reply is stripped before it is written. A reply that is only an orphan close tag is still an empty-reply error at the model layer.
8. `GET /api/events` streams the bus. `POST /api/chat` stores emit `message.created`. Debate turns emit `debate.round`.
9. `/api/config` includes `coordinator_priority` and `coordinator`.
10. Tests cover mode inference, verdict parsing, unanimous stop, think-tag stripping, event replay, and the page opening a new card key per round. They do not call a live model.

## SPEC. What phase 1 does not change

- HTTP and HTTPS stay on every node.
- Approve stays the write path.
- The daemon does not train and does not substitute a sibling model.
- Empty replies and a reply that is only `</think>` stay errors.
- Retrieval stays lexical unless embeddings exist.
- No lab secrets, hostnames, or addresses go into this document or the tree.
