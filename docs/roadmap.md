# Roadmap

## In the tree

- Public, private, and shared channels. Shared channels are an invitation list stored on the hub.
- Sidebar groups: `# general`, public hub repos, private project trees, shared channels, then archived and closed.
- Inside a group, pinned channels stay on top in reverse alphabetical order. The rest follow how often the node opens them, then reverse alphabetical order.
- Per-node pin, mute, archive, close, and read cursor. `# general` can be muted and cannot be archived or closed. Closing hides a channel and leaves its messages in the database.
- Unread counts on the node that has not looked at the reply. Mute hides the count.
- Hub audit of public and shared requests, model calls, shares, and pipelines.
- A key file per node. When the hub has `node.peer_keys_dir`, mutating calls must carry that node's MAC. The audit row uses the verified id. Without the directory, the old self-declared label still works so a lab can roll keys after the binary is up.
- Shared channels keep the node-id invite and also an invitation token. The hub stores the token hash. The token is shown once to the owner. Joining with the token adds the caller.
- Git push pipelines record old sha, new sha, the ref, and whether the push was forced. The marker is `XMESH_GIT` on the task output. `--force`, `--force-with-lease`, a `+refspec`, or `git_force: true` on the pipeline counts as a force-push.
- Diff inspector in the side panel: file and line counts, conflict markers, a large-diff warning, trailing whitespace, plus optional `git.inspect_command` and `git.status_command`. `scripts/inspect-diff.sh` and `scripts/status-check.sh` print one finding per line. Approve is still required before a write, and findings do not disable the button.
- Mutual TLS for gRPC and for `/api/mesh/*` when `node.mtls_ca_path`, `node.mtls_cert_path`, and `node.mtls_key_path` are set. `node.mesh_tls_addr` is the client-certificate port. The UI ports restrict `/api/mesh/*` to localhost only after that TLS is configured. The per-node MAC is unchanged.
- A pending agent reply can be stopped on its own. The UI timer stops when the daemon confirms, and the stored status is `cancelled`. Other models in the turn continue. `POST /api/chat/steer` adds a clarification to a running reply without rebuilding its context.
- Sub-agents. A model emits an `agent` fence. The hub (or the daemon itself, when it has no hub) admits the least busy host that advertised the model and is under `models.max_inflight`. A full host is refused. The default is on.
- Read-only calendar context from `calendar.ics_url`. A schedule question inserts the next seven days. See [integrations.md](integrations.md).
- Agentic review is a per-channel switch next to Send. Off stores the message and does not call a model. The default is on.
- A public reply's thread link shows `thread (total/unread)`. The unread count is the red bubble. Opening the thread marks it read on this node.
- inotify on `git.project_roots` and `git.bare_repos_root` when `git.watch_changes` is true (the default). A save outside the browser reindexes that project. A deleted or renamed directory drops the channel the scanner created. `git.watch_changes: false` leaves the startup scan and turns the watch off.
- Content-addressed blob IR, front-coded tree manifests, role slices, and hunk alignment before `git apply`. See [ir.md](ir.md).
- Local reply outbox, 12-second host leases, and one debate reassignment when a speaker fails. See [journal.md](journal.md).
- Weighted node roles and a rolling debate state. Round 0 keeps the project context. Later rounds send the current diff, the previous delta, and the open issues. A `REJECT` votes the candidate down and a `CONSENSUS` votes it up. A code graph stops early on consensus with nothing left open. A debate graph ends at the round cap, or when every seat in the pass agreed. See [roles.md](roles.md).
- Channel mode, trust tier 0 on `free/` channels, coordinator-priority advertisement, and `GET /api/events`. A public or shared chat on a node runs on the configured hub. Actor keys, invites, and `xmesh-gate` are in [architecture-v2.md](architecture-v2.md).
- Stage 2 on this branch: DR-72 row-level `trust_tier`, DR-73 hub idle timer and durable peer registry, and DR-74 pipeline seats, two-line status bar, `[ACCEPTED_DIFFS]`, seat backoff, `allow_tools: false`, and sub-agent reply traces. The idle timer stays off until `idle_jobs.enabled` is true.
- DR-75 through DR-79: in-daemon native tool loop, tool backend, turn-budget eviction, optional provider telemetry, `models[].context_window` on `/api/config`, and the provider knobs that change those limits without a rebuild. See [architecture-v2.md](architecture-v2.md).
- DR-80 and DR-81: isolated `check`/`exec` sandbox, unified tool registry, `list_files`, and `git_diff`. See [dr-80-81.md](dr-80-81.md).
- DR-82: one-time ephemeral `run_script` on that sandbox. See [dr-82.md](dr-82.md).
- DR-83: root `AGENTS.md` and `.xmeshd.rules` discovery and prompt injection. See [dr-83.md](dr-83.md).
- Lab topology and the common debate sequence are in [lab-topology.md](lab-topology.md) and [debate-sequence.md](debate-sequence.md).
- DR-84 autonomous patch audit is landed in [dr-84.md](dr-84.md). The review collisions in that record are closed.
- DR-85 token telemetry is landed in [dr-85.md](dr-85.md). The review collisions in that record are closed.
- DR-86 crontab tick is landed in [dr-86.md](dr-86.md). The review collisions in that record are closed.
- DR-87 optional Git-backed knowledge base is landed in [dr-87.md](dr-87.md). The review collisions in that record are closed.
- Operator votes on a model reply. A useful and an avoid vote on the same prompt become a preference pair stored on that daemon. An upvote that contains a diff becomes an exemplar in the next prompt. Export is `POST /api/preferences/export`. Training stays outside the binary. See [adaptation.md](adaptation.md).
- Hub-proxied models, including Gemini, are selectable on every node. The menu groups them under the hub's node id because the API key stays on the hub.
- Chat times are epoch milliseconds in the database. The UI draws a day divider and a clock without seconds on each bubble.
- HTTP and HTTPS for the same UI. Desktop notifications work in a secure context: localhost, or HTTPS after the browser allows the certificate.
- SSH local forwards for a node that is not on the hub LAN. See [remote-access.md](remote-access.md).

## QA, when you want it

Not a new product. A named pipeline and the inspector hooks are enough to start:

- A `test` pipeline whose argv is the repo's test command. The audit row is `task.execute` with the exit code. The chat does not get a shell string.
- Point `git.inspect_command` at `scripts/inspect-diff.sh` or at a wrapper that prints one finding per line. Approve stays manual.
- Point `git.status_command` at `scripts/status-check.sh` or at another read-only status command. Failing findings stay visible and do not block approve.
- Keep flaky suites out of the default path. A separate pipeline name (`test-full`) is easier to audit than a flag buried in a prompt.

## Not planned

- User accounts, passwords, or a nickname that follows a person between machines. Optional actor keys are signatures, not accounts.
- Replacing Wrike, Miro, or Google Docs. The chat can point at them and, later, file an audited action. It does not become the board.
