# Operations

## DR-27. Build and test

```sh
cargo test
cargo build --release
scripts/preflight.sh
```

`scripts/preflight.sh` is the full check: `cargo fmt --check`, clippy with `string_slice` denied, tests, and `cargo-deny` or `cargo-audit` when those tools are installed. `scripts/preflight.sh quick` runs clippy only. The git hooks keep those calls commented out until the tree is rustfmt-clean.

The binaries are `target/release/xmeshd` and `target/release/xmesh-gate`. Tests cover HMAC checks, workspace confinement, SQLite round-trips (including private forks), placeholder rewrite, config merge, retrieval, OpenAPI kind detection, an in-process OpenAI stream, the daemon's own `/v1` JSON shapes, a shared bare-repo root beside a local checkout, the role-graph order, the handoff from one pipeline seat to the next, code-mode early consensus stop, debate-mode unanimous stop, leftover think tags, the event journal, actor sign and verify, invite claim, actor revoke, the lab-local actor read, the gate route allowlist, gate bearer purge, public-chat delegation, Hermes catalog ids, the check that a node Hermes id is not sent to that node's Ollama provider, the check that a Hermes reply keeps the node id, IPv6 neighbour URLs, `reasoning_effort` on an OpenAI request, usage blocks from OpenAI and Ollama streams, context-fill colours, the roles-graph Minimize control, think-tag splits across stream chunks, Unicode think-tag streams one character and one UTF-8 byte at a time, extra reasoning fields, and the status bar staying with a live reply across a chat switch. They do not call a live model server. Against a running daemon, `scripts/openai-api-test.sh` checks the HTTP routes. DR-72, DR-73, and DR-74 tests cover quarantine, quiet-mesh, stamp round-trip, seat readiness, and the pipeline controls. They also do not call a live model. Template tests cover compiled-in fallback, a roles-directory override, a UI override, copy-if-missing install, keeping a user edit, replacing an unedited older shipped copy, and treating a channel with no repository as free-style. DR-75 through DR-79 tests cover the prerequisite gate, the DR-77 budget formula, catalog `context_window`, capability cache, and the idle backend `gen_tps` rule. DR-83 tests cover rules-block caps, skip cases, named-file attach, and retrieve or IR dedup. DR-84 tests cover roles-graph activation, patch markers, self-approval, a reviewed side-branch commit, and a failed apply. DR-85 tests cover cost, estimate fallback, budget windows, Gemini usage metadata, and caller-scoped rollups. DR-86 tests cover the managed crontab block, closed status and seat sets, and caller-scoped schedule rows. DR-87 tests cover card split, `[AVOID]` prefix, lexical rank, omitted scope, first-vote score, tombstone hash, unvoted hits, Tier 0 skip, and an empty knowledge clone that waits for the first remote branch. Chat worktree tests cover an in-place branch switch, recovery after a missing checkout leaves a stale `git worktree` registration, and a second chat attaching a branch that another worktree already holds. Git command tests cover the per-repository `safe.directory` argument. Inspector tests cover resize, pin, reject-with-reason, stored deploy notes, and side-by-side patch review. Access-matrix tests cover local sandbox tools defaulting on for every role, cloud tools defaulting off, and config turning cloud tools on. Debug-stop tests cover an empty visible reply and a tool-trace-only turn. Chat-search tests cover regex escape, body-before-thought ranking, 20-hit pages, and skipping private channels unless asked. The sidebar test covers the unpin icon on a pinned channel row. A private debate journal stays on the node and does not take a hub sequence number. Sandbox tests cover uid lookup and OpenSSH startup on a local run. Ledger tests cover a repeated `exec` returning the previous body. Eviction tests keep the newest tool body readable. Ollama stream tests cover a reasoning field and a native `message.tool_calls` object. They stay off a live model server. A manual enablement pass on the first local OpenAI-compatible candidate is separate from `cargo test`.

```sh
xmeshd models http://127.0.0.1:11434
xmeshd check /etc/xmeshd/local.yaml /etc/xmeshd/cluster.yaml
```

## DR-28. Install a hub

1. Build the release binary.
2. Choose a database URL or leave it empty to use SQLite.
3. Export `XMESH_DATABASE_URL` only if a server database should be used. Create the role with `db/init_postgres.sh` or `db/init_mysql.sh` first. Those scripts require `XMESH_DB_USER`, `XMESH_DB_PASSWORD`, and `XMESH_DB_NAME`.
4. Export `XMESHD_OPENAI_BASE_URL` (for example `http://127.0.0.1:11434/v1`) when a local OpenAI-compatible server should be the provider.
5. Run `scripts/provision_example.sh` as root. It creates the `xmeshd` user, `/var/lib/xmeshd`, `/var/log/xmeshd`, `/etc/xmeshd/roles`, `/etc/xmeshd/patterns`, an HMAC key if one is missing, and `/etc/xmeshd/local.yaml`. The first daemon start copies missing templates from the compiled-in `patterns/` files and does not overwrite a file already edited on disk.
6. Put API keys in `/etc/conf.d/xmeshd` if a provider needs them.
7. Start it with `rc-service xmeshd restart` on OpenRC.

Copy `/etc/xmeshd/hmac.key` to every node. Do not commit it.

The hub indexes `git.bare_repos_root` in the background. A bare repo with an empty HEAD is skipped. Each repo contributes at most 200 text files and the walk stops after 8 seconds, so a large tree cannot pin the process. Drop a `.xmeshignore` file in a bare repo to exclude it. Install `githooks/post-receive` on the bare repo so a push calls `/api/internal/reindex`.

`node.id` is required. The daemon refuses to start when it is missing or blank. That id is the author shown on messages this machine sends, unless the name box in the UI (or `xmeshd cli` `/alias`) stores a different name. The override is one row on that node.

`xmeshd cli` is a prompt against a daemon that is already running. It does not bind a port. See [cli.md](cli.md).

`scripts/harvest-context-cloc.sh` is the outline command to use when `cloc` is installed. It prints a cloc summary and then source and header bodies, and stops after a size budget. If `cloc` is missing it runs `scripts/harvest-context.sh`.

## DR-29. Install a node

```sh
scripts/provision_node_example.sh ./target/release/xmeshd /path/to/hmac.key http://hub.example:8443
```

Set `XMESHD_OPENAI_BASE_URL` when the model server is not on `127.0.0.1:11434`. Set `NODE_ID` when the short hostname is not the label you want stored on rows.

The node serves the UI on port 8080 and gRPC on 8443. Private channels never leave the machine. Public channels and the `general` channel are read from the hub.

To watch a checkout:

```yaml
git:
  watched_repos:
    - namespace: "app"
      local_path: "/srv/projects/app"
      base_branch: "origin/master"
```

Create a channel whose namespace is `app`. Leave it private and the diff stays local. Mark it public and the diff is uploaded.

## DR-30. Day to day

- Open `http://<machine>:8080`. Pick a channel. Ask for a change. Inspect the diff. The inspector can be resized, unpinned, and pinned back. Patch review shows the branch state beside the candidate result. Approve it only after the workspace and the pipeline name are filled in. Reject needs a reason and leaves the repository unchanged. Approve and reject notes stay in the thread history.
- Fork a public thread when the next steps should stay on this machine. The fork prompt asks for a destination name and `head,tail` counts (how many leading and trailing messages to copy).
- Pin a rule with "Pin Raw" when the wording must be exact. "Distill Learn" asks the model to compress a note first.
- `xmeshd export` before a database move. The `.pb.zst` file contains private rows; treat it as private data.
- Model stream and tool-loop failures go to the daemon log with timestamps. On OpenRC that is `/var/log/xmeshd/stdout.log` and `/var/log/xmeshd/stderr.log`. A Fermion call owned by `zenbook-ux582l` is parsed on that node first. The coordinator then logs an empty reply, an incomplete tool call, a length-cap stop, a continuation reply that promised more lookups, a lookup stop after the round cap, a final-answer call after that cap, a relay failure, or a failed sub-agent reply. The log line names the model and, when the chat loop has them, the channel and thread. It does not write prompt text, file bodies, or provider secrets.
- Debug on a stored reply opens `/api/messages/debug`. The `detail.stop` object names why the turn ended: `finished`, `empty_visible`, `tool_trace_only`, `lookup_cap`, `idle_timeout`, `cancelled`, or `provider_error`. `detail.stop.detail` is the same sentence stored in `detail.error` when the turn failed or stopped on a tool trace. It includes duration, idle timeout, visible and thought character counts, token counts when the backend sent them, and the tail of the captured thought. A node copies that full `detail` from the coordinator history row, so the laptop Debug pane matches the hub.

## DR-31. Syncing this repository

Source moves by Git. `rsync` is only a fallback when a machine cannot fetch. Do not rsync `/etc/xmeshd/` between machines: the HMAC key is copied by hand, and each `local.yaml` has a different `node.id`, mode, and model URL.

After a pull, rebuild, install the binary over `/usr/local/bin/xmeshd`, and restart the service. A running daemon keeps its old binary until the restart.

## DR-32. What the tests do not prove

They do not open a real Postgres or MariaDB, and they do not apply a diff to a Git worktree. After pointing `storage.primary_url` at a server, restart once and confirm `/api/health` returns `"ok": true`. `xmeshd check` confirms the file parsed before that restart.
