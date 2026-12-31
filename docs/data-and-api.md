# Data and API

Schema version on the wire is 2. Protobuf field numbers only grow, so a version 1 dump still imports. New tables are created with `CREATE TABLE IF NOT EXISTS` on startup. On PostgreSQL and MariaDB/MySQL the daemon also widens `session_messages.author` to `TEXT` so a `provider/model` id fits.

## DR-23. Tables

`context_entries` holds source chunks, pins, learned notes, and exemplars. `preference_pairs` and `entry_stats` stay on the daemon that recorded the vote. They are not in the sync envelope. `trust_tier` is optional and nullable (`0..=3`). `NULL` keeps the channel baseline in [architecture-v2.md](architecture-v2.md). `peer_registry` holds the last accepted `HostLoad` summary on the hub primary database.

| Column | Notes |
| --- | --- |
| `id` | BLAKE3 hex, primary key |
| `namespace` | Channel or repository name |
| `entry_type` | 1 dynamic, 2 pinned, 3 learned, 4 exemplar. Pinned rows are not replaced unless the write sets force |
| `embedding` | Raw little-endian `f32` bytes. Empty when embeddings are off |
| `origin_node` | `node.id` of the writer |
| `trust_tier` | Optional `0..=3`. `NULL` keeps channel inference |

`session_messages` holds chat turns. `threads.visibility` is `private` or `inherit`. A missing row means inherit. Public exports and hub sync skip `private` threads. A private debate journal stays on the node that ran the debate. The hub rejects a journal write for a private channel or a private thread, a failed public journal write does not fall back to a local sequence, and a node does not copy a hub sequence number onto a different local message.

`actors` holds `actor_id`, `pubkey`, `display_name`, `added_by_sig`, `scopes`, and `revoked`. `actor_invites` holds a blake3 hash of a single-use invite, the scope, and the expiry.

`channels` holds `name`, `visibility` (`public`, `shared`, or `private`; `open` stores as `public`; empty stores as `private`), `namespace`, `origin_node`, `context_namespaces` (JSON array), and `updated_at_ms`. DR-87 adds local `knowledge_index`, `knowledge_proposals`, and `knowledge_stats`. See [dr-87.md](dr-87.md).

MySQL statements use `?` placeholders. PostgreSQL and SQLite use `$1`. The rewrite is covered by a unit test; the SQLite path is covered by a round-trip test.

Files:

- `db/init_postgres.sql`, `db/init_mysql.sql`, `db/init_sqlite.sh` — schema
- `db/init_postgres.sh`, `db/init_mysql.sh` — role creation from `XMESH_DB_USER`, `XMESH_DB_PASSWORD`, `XMESH_DB_NAME`

`xmeshd export <db_url> <file.pb.zst>` writes a zstd protobuf envelope, including private rows. That file is a backup of one machine. `xmeshd import` loads it. `xmeshd migrate <from_url> <to_url>` copies entries, messages, and channels between two URLs.

## DR-24. gRPC `xmeshd.v1.ClusterService`

| RPC | Behavior |
| --- | --- |
| `SyncContexts` | Upserts entries. Applies messages unless the thread is private. Applies channel records only when `visibility` is `public` |
| `QueryNodeContext` | Public envelope for one namespace: entries, non-private messages, public channel rows |
| `ListChannels` | Public channels only |
| `AppendMessage` | Stores one public message. Sequence 0 is assigned. Rejects a private thread |
| `ExecuteTask` | Verifies HMAC and expiry, then apply and optional pipeline |

## DR-25. HTTP

The UI is `GET /`. JSON routes:

| Method | Path | Body or query |
| --- | --- | --- |
| `GET` | `/api/health` | `{ok, mode, embeddings}` |
| `GET` | `/api/config` | `{default_model, models[], mode, node_id, embeddings, coordinator_priority, coordinator, coordinator_epoch}`. Each `models[]` entry is `{id, provider, host, model, label, kind, coding_rank, proxied, context_window?, cloud}`. `context_window` is the discovered window for `id`, omitted when unknown. A node copies the field when it merges the hub catalog. The hub copies an exported model's window from the owning node's load report. The value is the discovered window, not the DR-77 effective window. `cloud` is true for a cloud provider. The chat tools checkbox stays hidden when every selected model is cloud. |
| `GET` | `/api/internal/backend-status?model=&local=1` | Parsed provider telemetry for one model. `local=1` polls only this daemon's provider. Without `local`, an exported model is asked of the owning node. The gate denies this route. |
| `GET` | `/api/status` | Index progress. `embeddings: false` means lexical retrieval. This route is not a model-server status document |
| `GET` | `/api/pulse?channel=&thread=` | Status-bar meters for that chat: debate round and turn, the partial reply, context tokens, speeds, worker hardware, coordinator id, coordinator hardware, and coordinator load. A node proxies a public or shared chat to the coordinator. An empty channel returns coordinator meters. DR-78 may copy selected numeric fields from an optional provider status poll into these meters. Backend fields stay labeled and never write `cache_hit`. |
| `GET` | `/api/usage` | DR-85 usage aggregates for `window=24h\|7d\|30d` and `group_by=project\|actor\|model\|seat\|thread`. `xmesh-gate` requires a signed actor. Results are only the caller's rows: signed `actor_id`, or `node_id` on an unsigned local UI session. A worker merges coordinator caller rows with local private-chat rows. See [dr-85.md](dr-85.md) |
| `GET` | `/api/cron/schedules` | DR-86 schedule list. Returns only the caller's rows. An unsigned local UI session uses `node_id`. A worker proxies to the coordinator. See [dr-86.md](dr-86.md) |
| `POST` | `/api/cron/schedules` | DR-86 schedule create or update. An unsigned local UI session uses `node_id`. Optional `seat` names a live role; omitted `seat` uses the channel default. `channel_id` must be public or shared |
| `DELETE` | `/api/cron/schedules/:id` | DR-86 schedule delete. Removes only a row owned by the caller. An unsigned local UI session uses `node_id` |
| `POST` | `/api/internal/cron/tick` | DR-86 `cron-tick` hop to the local UI port. The gate denies this route. Duplicate `(schedule_id, slot)` returns success without a second dispatch |
| `GET` | `/api/events` | Multiplexed SSE. Frames carry `event_seq` and `kind` (`message.created`, `pulse.updated`, `debate.round`). `Last-Event-ID` replays the in-memory journal. DR-74 adds `subagent.completed` with the worker, line count, status, and reply. See [architecture-v2.md](architecture-v2.md) |
| `GET` | `/api/hardware` | This machine's RAM, VRAM or shared memory, and the `ollama ps` processor split when a model is loaded |
| `GET` | `/api/channels` | Sidebar rows. Group, pin, mute, archive, close, read cursor, and unread count are per node. On a hub, each indexed bare repo is a public channel. On a node, each directory under `git.project_roots` is a channel, plus hub channels this node is allowed to see. A public repo keeps its name and tracks the hub. A private checkout of that same name is stored as `local/<name>` and is not replaced by the public one. The sidebar shows both, the private row labeled with the repo name. A pinned row shows the unpin icon on the right. Unpinned rows show no pin icon. The icon runs the same Unpin action as the channel menu |
| `POST` | `/api/channel-state` | Update that node's pin, mute, archive, close, or read cursor. `# general` rejects archive and close |
| `POST` | `/api/presence` | Which channel this node's UI is looking at. A model reply is unread when the UI is elsewhere or the page is hidden |
| `POST` | `/api/share` | Invite node ids into a private channel. Returns an invitation token once. The hub stores the token hash, the transcript, and the membership |
| `POST` | `/api/join` | `{channel, token}`. The hub adds this node when the token matches or the node is already a member |
| `GET` | `/api/audit` | Hub log of public and shared activity. A node proxies this from the hub |
| `POST` | `/api/internal/complete` | One streamed completion. Used by nodes so the hub can reach every configured host. Each call is independent |
| `POST` | `/api/channels` | `{name, visibility, namespace, context_namespaces}`. `public` is pushed to the hub |
| `GET`/`POST` | `/api/threads?channel=` | Thread ids. `main` is always present. `POST {channel}` adds a blank thread and returns `{thread}` |
| `POST` | `/api/threads/fork` | Copies head and tail into a new private thread |
| `GET` | `/api/history?channel=&thread=` | Pulls a public thread from the hub, then returns local rows. A reply row may include `thought`, the stored trace that the UI shows and later prompts omit, and `detail`, the stored debug object. The stored trace keeps the last lookup round that still has a tool body, so a later ledger stub does not replace a successful `exec`. A node copies `detail` onto its local row. A main-thread row that opened a child includes `reply_thread`, `thread_total`, and `thread_unread`. A user row stored by the coordinator may carry `detail.owner`, the display name of the node that first sent the task. A `notice` row is the stored role-graph line; the UI shows it and later prompts omit it |
| `GET` | `/api/messages/debug?channel=&thread=&seq=` | The stored row plus `detail`. `detail.stop.reason` is `finished`, `empty_visible`, `tool_trace_only`, `lookup_cap`, `idle_timeout`, `cancelled`, or `provider_error`. `detail.stop.detail` explains the cutoff, including duration, idle timeout, character counts, and the thought tail |
| `POST` | `/api/thread-read` | `{channel, thread}` marks that thread read on this node |
| `GET`/`POST` | `/api/agentic` | Per-channel switch. Missing means on. `POST {channel, enabled}` |
| `GET`/`POST` | `/api/suggest-pref` | Per-channel ghost text. Missing means on. `POST {channel, enabled}` |
| `POST` | `/api/suggest` | `{channel, thread, prefix}` returns `{completion, source}`. `source` is `index`, `llm`, or `none`. See [suggestive-autocompletion.md](suggestive-autocompletion.md) |
| `POST` | `/api/chat-search` | SSE. `{query, private, page}` searches stored chats. `private: true` scans private channels first, then public and shared. Hits sort by body match count, then newer first, then body matches before thought-only. Results group by channel and thread, 20 hits per page. The query is compiled as a case-insensitive regex; an invalid pattern is escaped and matched as literal text. When embeddings are configured, a message that misses the regex can still match by cosine. A node merges its local rows with `POST /api/internal/chat-search` on the hub for public and shared chats. `POST /api/chat-search/cancel` stops the running search |
| `POST` | `/api/internal/chat-search` | Hub search of public and shared chats. Same body as `/api/chat-search`. HMAC. The gate denies this route |
| `POST` | `/api/mcp` | One MCP JSON-RPC frame. `204` when the frame is a notification. A tool argument `node` of `hub` or a neighbour name forwards that one call. The forward sets `x-xmesh-hop` so it is not forwarded again. See [mcp.md](mcp.md) |
| `GET` | `/api/analytics` | This node's messages, estimated tokens, users, models, nodes, channels, daily totals, and votes. The Stats window groups and sorts those rows |
| `GET`/`POST` | `/api/branch` | The branch this channel and thread reads. `POST {channel, thread, branch}` checks out a worktree under `git.sandbox_root`. A healthy checkout switches in place. If the directory is gone and git still has the registration, the daemon prunes that entry and adds the worktree again. `git worktree prune` can exit 0 after a permission error; that prune is treated as a failure and the add is not attempted. Git allows one attached checkout of a branch. Approve, merge, rebase, and Use detach another chat worktree that already holds that branch, then attach it on this chat |
| `POST` | `/api/git` | `{op, channel, thread, name, from, onto, left, right, diff, note}`. `op` is `branches`, `fork`, `use`, `merge`, `rebase`, `compare`, `review`, `apply`, or `note`. Fork creates `name` from `from`. `use` checks `name` out for this chat. The branch list alone does not check a branch out. Compare returns a unified diff between two branches. `review` returns the current branch files and the same files after the candidate patch. `apply` commits `diff` onto `name` in this chat's worktree and returns `{ok, text}`. A failure stays in `text`. Approve uses that branch. `note` stores a `deploy` history row so approve and reject results survive reload and stay in later model context. Every `git worktree` call names the repository with `-C`, because the daemon cwd is `/`. Every daemon `git` call also passes `-c safe.directory=<repo>` |
| `GET`/`POST` | `/api/chat-pref` | Selected models, multi, debate, the roles-graph switch, the think override, the reasoning-effort override, and the tools checkbox for this thread. Missing `tools` means on |
| `GET`/`POST` | `/api/pipeline` | The thread's role graph. `GET` returns `{yaml, graph, presets}`. `POST` `op` is `save` or `delete`. The stored record is YAML and includes `rounds`. A non-empty `name` keeps the pipeline for other threads. A role listed twice is refused. The same model may sit in more than one role. `rounds` overrides `debate_max_rounds` for that thread, up to 20 |
| `GET`/`POST` | `/api/prompts` | Prompt library and the active general, machine, chat, and role texts. `GET` builtins are the templates currently loaded for each role. `POST` `op` is `apply`, `save`, or `delete`. A saved role text wins over `/etc/xmeshd/roles` and the compiled-in default |
| `POST` | `/api/inspect` | `{diff}` returns `{findings, blocks_approve:false}` from the built-in inspector, `git.inspect_command`, and `git.status_command` |
| `POST` | `/api/chat` | SSE. `agentic: false` stores the message and does not call a model. The field defaults to true. `tools` defaults to true and is the chat tools checkbox. Cloud providers ignore that field and follow `sandbox_tools`. A `status` event whose text is `cancelled` means that model stopped. On a node, a public or shared thread is forwarded to the hub `POST /api/internal/run-graph`. A private thread stays on this node |
| `POST` | `/api/internal/run-graph` | Coordinator execution of a delegated public or shared chat. Same body as `/api/chat`. The node sets `owner` to its display name so the stored task keeps the coordinator as author and the initiator as owner. The coordinator keeps running if the subscriber disconnects. Nodes send only public or shared work |
| `GET` | `/api/internal/context-snapshot?channel=&thread=` | `{node, coordinator, channels, public, messages}` for public and shared context on this daemon |
| `POST` | `/api/internal/coordinator/transit` | `{to, from?, channel?, thread?}`. Hub stores the new coordinator, bumps the epoch, and returns hub and `from` snapshots. Does not stop in-flight workers. A node forwards to the hub |
| `POST` | `/api/actor/invite` | `{name, scope, ttl_secs}` from a lab node. Returns a one-time invite code and the claim path `/api/gate/claim` |
| `POST` | `/api/actor/claim` | `{invite, pubkey, name?}`. Burns the invite and stores the actor. The public key is required. The reply has no private key |
| `POST` | `/api/actor/revoke` | `{actor_id}` marks the actor revoked. The writing node refuses that actor at once. Peers replicate the row on the next sync |
| `GET` | `/api/actor/{actor_id}` | Lab-local read of one actor row: `actor_id`, `pubkey`, `display_name`, `scopes`, `revoked`. `xmesh-gate` polls this route on its own short interval and purges the matching bearer when the row reports `revoked`. Excluded from the gate's external allowlist |
| `POST` | `/api/chat/cancel` | `{channel, thread, model}` stops that pending agent reply. `409` when nothing is running |
| `POST` | `/api/chat/steer` | `{channel, thread, text, model?}`. `model` empty steers every running reply in the thread. Applied after the current call, same context. `409` when nothing is running |
| `POST` | `/api/chat/feedback` | `{channel, thread, seq, vote, note}`. `vote` is `1` or `-1` on a model reply. A note becomes a learned entry. An upvote that contains a diff fence becomes an exemplar |
| `GET` | `/api/preferences?channel=` | Preference pairs on this daemon. Does not mark them exported |
| `POST` | `/api/preferences/export` | `{channel}` returns `{count, jsonl}` and stamps rows that were not yet exported. A `free/` channel is Tier 0 and exports no pairs. Exact `free` is also Tier 0. Rows whose `trust_tier` is 0 or 1 are also dropped |
| `GET`/`POST` | `/api/internal/load` | In-flight reply counts. Daemons post `{node, inflight, capacity, models, roles, active, progress_ms, stalled, updated_ms, suspended, last_operator_activity_ms}`. A report older than 12 seconds is ignored. The hub is the board. The hub persists every accepted summary on the primary database before `2xx`. Until `registry_loaded`, `POST` and `GET` return `503`. DR-85 adds optional `usage_rollups`. Older peers omit the field and parse as an empty list. See [dr-85.md](dr-85.md) |
| `POST` | `/api/internal/journal` | Idempotent reply accept. The same attempt id returns the stored sequence. An older attempt for that round is `stale` |
| `POST` | `/api/internal/debate` | Upserts the debate checkpoint. A row already marked `consensus` or `degraded` stays that way |
| `POST` | `/api/internal/delegate` | `{model, task}` runs one sub-agent. `429` when this daemon is at `models.max_inflight`. `403` when sub-agents are off |
| `GET` | `/api/memory?channel=` | Pins and learned notes |
| `DELETE` | `/api/memory?id=` | Deletes one context row |
| `POST` | `/api/memory/learn` | `{channel, title, text, pin}`. `pin: false` asks the model to distill first |
| `POST` | `/api/memory/promote` | `{id}`. Lifts a Tier 0 note to Tier 2. A code diff is refused |
| `GET` | `/api/knowledge/search` | DR-87 card search. `read` scope. `scope=shared\|local`, optional `channel_id`. Missing `general` is `public`; any other missing channel is `private`. Shared `channel_id` with `scope=shared` needs `member_state`. See [dr-87.md](dr-87.md) |
| `GET` | `/api/knowledge/proposals` | DR-87 pending proposals. `read` scope. Same `scope`, `channel_id`, missing-row, and shared membership routing |
| `POST` | `/api/knowledge/proposals` | DR-87 quarantined proposal. `submit` scope. Tier 0 and private channels are `403` |
| `POST` | `/api/knowledge/cards/:card_id/vote` | DR-87 card vote. `{vote}` is `1` or `-1`. `submit` scope |
| `POST` | `/api/knowledge/proposals/:proposal_id/approve` | DR-87 writes an approved card into `repo_dir`. Signed sessions need `approve`. Unsigned local UI uses `node_id` |
| `POST` | `/api/knowledge/proposals/:proposal_id/reject` | DR-87 marks a proposal rejected. Same `approve` rule as knowledge approve |
| `POST` | `/api/knowledge/reindex` | DR-87 rescan of `repo_dir`. Same `approve` rule as knowledge approve |
| `POST` | `/api/internal/suspend` | `{sleeping}`. Sleep waits for `inflight == 0`, then publishes `suspended: true`. Wake gates admission until the `suspended: false` frame commits |
| `POST` | `/api/internal/peer-release` | `{node}`. Drops one fail-closed or stale peer from the idle board |
| `POST` | `/api/internal/operator` | Stamps `last_operator_activity_ms` |
| `POST` | `/api/task/approve` | Signs and forwards a diff. See [architecture.md](architecture.md) |
| `POST` | `/api/internal/reindex?namespace=` | Re-reads one bare repo. The `post-receive` hook calls this on the hub |
| `GET` | `/api/model-status` | `{models:[{id, status}]}`. `status` is `up`, `down`, or `unknown`. The menu paints those as green, red, and yellow. The hub copies an exported loopback model's status from the owning node. `?local=1` returns only this daemon's own probes |
| `GET` | `/v1/models` | OpenAI list of this daemon's catalog. Each `id` is `provider/model` |
| `GET` | `/v1/models/{id}` | One model object. The id may contain `/` |
| `POST` | `/v1/chat/completions` | OpenAI chat. `model` is a catalog id. `stream: true` returns `chat.completion.chunk` events and `[DONE]`. `model` may be `channel:<namespace>` to attach that channel's context and use the default model |
| `POST` | `/v1/completions` | OpenAI text completion. `prompt` is a string or an array of strings |
| `POST` | `/v1/embeddings` | OpenAI embeddings. `input` is a string or an array of strings |
| `POST` | `/v1/responses` | A responses-shaped reply built from the same chat call |
| `*` | `/v1/…` | Any other `/v1` path returns an OpenAI error object |

Channel names are 1 to 128 characters from `[A-Za-z0-9_.:/-]`.

## DR-26. UI bindings

The status bar is the bottom-most row of the window and spans the full width, under the channel list, the chat, and the side panel. It follows the open chat. While a reply is running it shows a spinner, the debate round and turn, the active model and stage, the turn timer, context fill, token speeds, reasoning effort, the coordinator label, and the hardware of the machine running that model. The bar is two lines: the coordinator and that coordinator's internals on the first, and the open chat's `[node/model]` with that worker's internals on the second. The steer box completes a line that starts with `/` the same way the composer does. A new debate round opens a new bubble for each seat. Context fill is green through 70%, yellow from 70% to 85%, and red above 85%. Switching chats parks the live reply and puts it back, including the partial thought, when that chat is opened again. After the reply is stored, the same thought block stays on the history bubble. A Hermes reply is stored under `{node}/hermes-agent`, not `hermes/hermes-agent`. Native tool-call tokens move the worker stage to `TOOL` while the call is streaming. Pulse meters keep updating while a tool round is in flight. When the turn ends, the stage becomes `done`, `error`, or `cancelled`, and the timer stops at the finished duration. An exported model reads worker hardware from the node that owns that model.

The roles-graph panel has Minimize and Restore. Minimize leaves one line and hides the seats until Restore. The page loads `/api/config` and fills the model select from `models[].id`, labeled `model : host`, grouped by host. Each option starts with a yellow bullet. `/api/model-status` then paints the bullet green when the provider lists that name, red when the provider answered and the name is missing, and yellow when the probe did not get a list. Proxied models, including Gemini, are a group under the hub. Strings are still accepted so an older response shape does not blank the list. Enter sends. Shift+Enter inserts a newline. The composer is not named `prompt`, so it does not replace `window.prompt`. The suggest checkbox is per channel and defaults to on. Tab inserts the ghost suffix. Esc clears it. Code fences show the fence language, not the UI language. A `diff` fence, including one that arrives at the end of a stream, adds an inspect button. The side panel then asks `/api/inspect` and shows the findings above the diff. History draws a day divider and a clock without seconds. The stored value stays `created_at_ms`. New channels ask for `private` or `public`. Public names are prefixed with `#`, private names with `·`.

The header is two rows: the title and model controls on the first, and the search box, Find button, and private checkbox on the second. Search covers every chat. Enter starts the search. Find becomes Cancel while the spinner runs. Cancel, a chat switch, or leaving the search box stops the search and drops leftover work. Results replace the chat body, grouped by thread, 20 hits per page, with match highlighting. The search box uses the same suggest completion as the composer.

A finished reply keeps `generation took …` on the right of the status row. The left side is a filled circle: yellow while the reply is pending or unknown, green after a clean stream end, red on any reply error. The red row also shows a one-line error. A role-graph notice is stored as `[status]` and stays in the chat after reload. When the coordinator stores a task sent from another node, the header is `[coordinator] (owner: [initiator])`.
