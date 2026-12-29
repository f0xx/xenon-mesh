# Architecture

```text
 browser  --HTTP-->  node or hub daemon  --gRPC-->  hub daemon
                         |                              |
                     local SQLite                 Postgres / MariaDB / SQLite
                         |                              |
                     working tree                 bare repos under git root, including a shared mount of that tree
                         |
                     model provider (OpenAI-compatible, Ollama native, Gemini, or a local Hermes agent)
```

Both modes serve the same HTTP UI and the same gRPC `ClusterService`. The mode flag changes what they persist and what they index.

## DR-8. Processes

| Piece | Role |
| --- | --- |
| `xmeshd` gRPC | Context sync, public channel list, public message append, signed task execution |
| `xmeshd` HTTP | Chat UI, history, memory, diff approval, OpenAI-compatible `/v1` routes, and MCP at `POST /api/mcp` |
| Indexer (hub only) | Walks bare repos, skips binaries and files over 64 KiB, stores up to 300 text files per repo |
| Watcher | On `git.watched_repos`, debounces 10 seconds, stores the worktree diff, and uploads it only when that namespace has a public channel. A second watch, on by default, follows `git.project_roots` and `git.bare_repos_root` and updates the channel list. Opens and atime updates are ignored, so reading a bare repo does not reindex it |
| Model hub | Discovers models, streams tokens, embeds when the endpoint supports it |

The HTTP listener defaults to `127.0.0.1:8080`. Set `node.http_addr` to `0.0.0.0:8080` when other machines on the LAN should open the UI. gRPC defaults to whatever `node.listen_addr` says (the examples use `0.0.0.0:8443`). Once mutual TLS is configured (`mesh_tls_addr` or the certificate files), `/api/mesh/*` on the UI ports answers only for a localhost peer and remote mesh uses `node.mesh_tls_addr`. Until those files exist, mesh routes stay on the UI port so a lab can keep syncing. There is no user login on the UI.

Sub-agent admission is one scheduler. Daemons POST their in-flight count and their role weights to the hub at `/api/internal/load`. The hub is the board. A daemon with no hub is its own board. The least busy daemon that advertised the requested model and is under `models.max_inflight` gets the task. A discovered neighbour is asked directly at `/api/internal/delegate`. If that host cannot be reached, the supervisor runs the model through its normal provider route and says so. A host at its cap is refused.

A node holds one or more roles with a weight from 1 to 100. The heaviest weight for a role is the preferred seat. Round 0 of a debate is the only turn that builds project context. Later rounds keep that system text and replace the chat history with the current diff, the previous round's short delta, and the open issues. See [roles.md](roles.md).

A code question against a Git tree uses a content-addressed slice instead of a raw file dump. Blobs are compiled once, a tree is a front-coded manifest, and the node renders that binary view for the role it is playing. See [ir.md](ir.md).

A finished reply is stored in a local outbox before it is acknowledged. Load reports older than 12 seconds, and hosts that heartbeat without new tokens for 30 seconds, are not given new work. A failed debate step is retried once on another selected model of the same role. See [journal.md](journal.md).

Actor identity, trust tiers, channel mode, coordinator priority, hub graph execution, and `xmesh-gate` are in [architecture-v2.md](architecture-v2.md). DR-72 quarantine, the DR-73 idle timer, and DR-74 graph seats are implemented. DR-75 through DR-79 implement the in-daemon tool loop, tool backend, turn budget, provider telemetry, and provider knobs. Graph freeze and resume stay specified there. DR-80 and DR-81 implement the isolated sandbox and the unified tool registry in [dr-80-81.md](dr-80-81.md). DR-82 implements `run_script` in [dr-82.md](dr-82.md). DR-83 implements repository rules discovery in [dr-83.md](dr-83.md). DR-84 implements autonomous patch audit in [dr-84.md](dr-84.md). DR-85 implements token telemetry in [dr-85.md](dr-85.md). DR-86 implements crontab tick in [dr-86.md](dr-86.md). DR-87 implements the optional knowledge base in [dr-87.md](dr-87.md). Lab topology is in [lab-topology.md](lab-topology.md).

## DR-9. Chat flow

1. The UI `POST /api/chat` names a channel, a thread, a model id (`provider/model` or a bare model name), and the user text.
2. The daemon decides whether the thread is public. Public threads on a node are appended through the hub's `AppendMessage` RPC, which assigns the sequence. A private thread, or a hub outage, stays in the local database.
3. Context is assembled from local rows, hub rows for public namespaces, and a bounded scan of a matching watched worktree (200 files, 32 KiB each, no symlink that leaves the root, no `target/`, `.git/`, `node_modules/`, or similar).
4. Ranking mixes cosine similarity and token overlap when the query and the chunk share an embedding (`0.7` cosine, `0.3` lexical, including the file path). Otherwise it uses token overlap alone. Embeddings are optional. If the model server does not implement them, retrieval still works and the UI status shows `lexical`. Learned notes and upvoted diffs are ranked the same way. See [adaptation.md](adaptation.md).
5. The model streams `status`, `thought`, `delta`, and `done` events as SSE. Thinking models surface `reasoning` or Gemini thought parts as `thought` events. The thought is stored with the reply and shown in the thread. It is omitted from later prompts.
6. The answer is stored with the author set to the provider and model that actually answered.

## DR-10. Applying a change

1. The UI extracts a `diff` fence into the inspector. A pin control keeps the inspector in the side panel or floats it. Patch review shows the current branch files beside the same files after the candidate diff. Approve writes the patch. Reject needs a reason and does not write the repository. Both results are stored as `deploy` history. The user fills the node gRPC URL, the workspace path, and an optional pipeline name from `deploy_pipelines`.
2. `POST /api/task/approve` signs the task with the local HMAC key and calls `ExecuteTask`.
3. The node checks expiry and the signature, aligns hunks against the workspace, then `git apply`. On failure it returns stderr and does not run the pipeline.
4. A pipeline runs either directly or under `bwrap` with an optional network unshare. The bubblewrap command bind-mounts the workspace, hides `/etc/xmeshd` and `/root` with a tmpfs, and exits if the daemon does. The command list must be non-empty. The workspace must already exist and must sit inside `allowed_workspaces`.

## DR-11. Failure behavior

| Failure | What the daemon does |
| --- | --- |
| Primary database is down | Opens the SQLite file, creating the parent directory if needed |
| Model returns 404, 429, or 5xx | Tries up to two further models from the same provider, coding rank first |
| Model returns 401 or 403, or the connection is refused | Stops. Another model name will not fix a missing key or a down server |
| Embeddings endpoint refuses the call | Disables embeddings for the process and keeps lexical retrieval |
| Hub is unreachable during a public send | Stores the message locally and logs the failure. The next history load retries the pull. A finished reply also sits in the local outbox until the hub accepts that attempt id |
| A host's load report is older than 12 seconds | The scheduler treats that host as down |
| A host heartbeats but produces no token for 30 seconds | The scheduler treats that host as stalled |
| A debate speaker fails | One other selected model with the same role is tried, with a slice sized for that model. A second failure marks the step degraded |
| Bare repo scan exceeds 20 seconds | Skips that repo and continues |

## DR-12. Identifiers

Context row ids are BLAKE3 hashes of a stable string (`master:{namespace}:{path}` for bare files, `local:{node}:{namespace}:{path}` for a worktree scan, `diff:{node}:{namespace}` for a diff). Message ids are BLAKE3 of `channel:thread:seq`. Re-applying the same row replaces it. A public append with sequence 0 allocates `max(seq)+1`. If that sequence already holds different content, the hub bumps the sequence instead of overwriting.
