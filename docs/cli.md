# Command line

`xmeshd cli` talks to a daemon that is already running. It does not bind the HTTP or gRPC port. `xmeshd mcp` is the same idea for editors: it forwards stdin JSON-RPC to `POST /api/mcp` on that daemon. See [mcp.md](mcp.md).

```sh
xmeshd actor invite --name phone --scope read,submit --ttl 10m
xmeshd actor revoke <actor_id>
xmeshd peer release <node_id>
xmeshd coordinator transit [--from <node>] <node>
xmeshd cron-tick --schedule-id <id> --slot <utc_minute>
xmesh-gate
```

`xmeshd cron-tick --schedule-id <id> --slot <utc_minute>` posts one crontab slot to the local UI port. See [dr-86.md](dr-86.md). If the daemon is down, the command logs a warning and exits `0`.

`xmeshd peer release <node_id>` drops one fail-closed or stale peer from the hub idle board.

`xmeshd coordinator transit [--from <node>] <node>` asks the hub to move coordination to `<node>`. `--from` names the node being left so the reply can compare that node's public context with the hub. `--channel` and `--thread` add a message count for one thread. The command does not stop workers that are already running.

`xmesh-gate` is the edge proxy in [architecture-v2.md](architecture-v2.md). It listens on `XMESH_GATE_LISTEN`, forwards to `XMESH_GATE_UPSTREAM`, and keeps bearer tokens in `XMESH_GATE_VAULT`. `XMESH_GATE_POLL_SECS` is the revoke poll interval, default 5. `xmeshd actor invite` prints a one-time claim URL. That payload is not a login. `xmeshd actor` talks to the local daemon URL, or to `XMESHD_URL` when that is set.

```sh
xmeshd cli
xmeshd cli --url http://127.0.0.1:8091
```

With no `--url`, the address comes from `node.http_addr` in the local config. `0.0.0.0` is rewritten to `127.0.0.1`.

A line that starts with `/` is a command. Any other line is sent as a chat message on the current channel and thread.

| Command | Effect |
| --- | --- |
| `/help` | List the commands |
| `/channels` | List channels |
| `/use <channel>` | Switch channel and return to its `main` thread |
| `/thread [name]` | Show or switch the thread |
| `/threads` | List threads in the current channel |
| `/models` | List model ids from `/api/config` |
| `/model [provider/model]` | Show or select the model. Empty uses the daemon default |
| `/history [count]` | Print the latest messages. A finished reply includes `generation took …` |
| `/alias [name]` | Show or set the name stored on this node. An empty box falls back to `node.id` |
| `/suggest [on\|off\|text]` | Show or set ghost text for this channel, or print a completion of `text` |
| `/stats` | Messages, estimated tokens, users, models, nodes, channels, and votes on this node |
| `/branch [name]` | Show or check out the branch this chat reads. The worktree is not on a memory disk. A healthy checkout switches in place |
| `/send <text>` | Send one message |
| `/peer release <node>` | Drop one fail-closed or stale peer from the hub idle board |
| `/coordinator transit [--from <node>] <node>` | Move coordination to that node and print the context snapshots |
| `/quit` | Leave the prompt |

On a public channel's `main` thread, the daemon stores the question there and the model reply in a new thread named `m` plus the question's sequence. The client prints that thread name when the reply is saved. `/thread m12` opens it. A question asked while already inside a thread stays in that thread.

The name from `/alias` is the author on messages sent from this daemon, including the web UI on the same machine. It is one row in the node database, so it survives a new browser window.
