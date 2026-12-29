# Configuration

Schema **v1**. `xmeshd` loads `/etc/xmeshd/cluster.yaml`, then `/etc/xmeshd/local.yaml`, then environment variables prefixed with `XMESHD_`. Nested keys use `__` (`XMESHD_NODE__HTTP_ADDR`). Later sources override earlier ones.

`xmeshd check [local.yaml] [cluster.yaml]` prints the merged result. Database URLs are printed with the password replaced by `***`.

Examples:

- `configs/local.master.example.yaml` — hub
- `configs/common.example.yaml` — node
- `configs/local.example.yaml` — overlay fragment, not a complete file

A missing `schema` key means v1. `schema: 1` and `schema: v1` are the same. Any other value is refused at startup.

## How to read the tables

**Parser** is what the file must contain for `xmeshd` to start. **Empty** means the key may be omitted and the default is used. A key marked required fails the process when it is missing or, for `node.id`, blank.

## Top level

| Key | Parser | Format |
| --- | --- | --- |
| `schema` | empty means `1` | `1` or `v1` |
| `node` | required | map, below |
| `storage` | required | map, below |
| `git` | required | map, below. `bare_repos_root` may be `null` |
| `gemini` | empty | legacy map, used only when `models.providers` is empty |
| `models` | empty | map, below |
| `deploy_pipelines` | empty | map of name → pipeline |
| `calendar` | empty | read-only iCalendar feed, below |
| `browse` | empty | optional SearxNG origin, below |
| `adapt` | empty | learned-note decay, below |
| `mcp` | empty | optional code-RAG endpoint, below |
| `idle_jobs` | empty | hub idle timer, below. Off until `enabled` is true |
| `pricing` | absent | optional DR-85 rates and budgets. See [dr-85.md](dr-85.md). Omitted means cost `0` and no gating |
| `knowledge` | empty | optional DR-87 knowledge root. See [dr-87.md](dr-87.md). Unset `repo_dir` leaves DR-87 inactive |

```yaml
schema: 1
node:
  id: "hub"
  mode: "master"
  listen_addr: "0.0.0.0:8443"
  http_addr: "127.0.0.1:8080"
  hmac_secret_path: "/etc/xmeshd/hmac.key"
storage:
  primary_url: null
  fallback_sqlite: "/var/lib/xmeshd/cache.db"
git:
  bare_repos_root: null
```

## `node`

| Key | Parser | Format |
| --- | --- | --- |
| `id` | required, not blank | string. Stored as the author of messages this machine sends. Leading and trailing spaces are removed |
| `mode` | required | `master` or `node` |
| `listen_addr` | required | `host:port`, gRPC |
| `http_addr` | empty → `127.0.0.1:8080` | `host:port`, the chat UI. Set `0.0.0.0:8080` to publish it on the LAN |
| `https_addr` | empty | `host:port` for the same UI over TLS. Do not reuse the gRPC port |
| `tls_cert_path` | empty | PEM path. A self-signed certificate is enough once the browser allows it |
| `tls_key_path` | empty | PEM private key |
| `master_url` | empty | node only. Hub gRPC URL, including the scheme (`http://hub.example:8443`). Use `https://` once mutual TLS is on |
| `master_http` | empty | node only. Hub HTTP URL for the UI, model list, and completions. Each chat is its own request |
| `master_mesh` | empty | node only. Mutual-TLS URL for `/api/mesh/*`. Empty uses `master_http`. Plain HTTP mesh stays open until TLS material or `mesh_tls_addr` is set |
| `mtls_ca_path` | empty | PEM CA that signed the node certificates. Required together with the cert and key |
| `mtls_cert_path` | empty | this machine's certificate, signed by that CA |
| `mtls_key_path` | empty | matching private key |
| `mesh_tls_addr` | empty | `host:port` that requires a client certificate and serves `/api/mesh/*` |
| `hmac_secret_path` | required | path to the shared key file. The daemon hashes the file with BLAKE3. Copy the file, not a generated string |
| `node_key_path` | empty | this machine's identity key. The daemon hashes the file. Do not commit it |
| `peer_keys_dir` | empty | hub. Directory of `<node-id>.key` files. When it contains at least one key, mutating hub calls must be signed |
| `discover` | empty → `true` | bool. Advertise on the local network and list neighbours |
| `roles` | empty | list of `{role, weight}`. `role` is `hub`, `reviewer` (also `critic`, `analyst`), `coder` (also `patcher`), `assistant`, or `architect` (also `supervisor`). `weight` is 1–100. Several rows are allowed. See [roles.md](roles.md) |
| `coordinator_priority` | empty | 0–100. Unset means 100 on `mode: master` and 10 on `mode: node`. `0` means this machine never coordinates for the mesh. See [architecture-v2.md](architecture-v2.md) |

Role prompt text can be replaced by placing `<role>.md` in `/etc/xmeshd/roles`, or `<role>.j2` / `<family>_<role>.j2` in `/etc/xmeshd/patterns`. The built-in copies are used when those directories have no match. Startup copies a missing default and does not overwrite a file the operator edited. See [roles.md](roles.md) and [ir.md](ir.md).
| `allowed_workspaces` | empty → `[]` | list of absolute directories a signed `git apply` may touch |

`node.id` is the name shown on chat messages from this machine, in the form `[hub]` or `[build-2]`. It is not a login.

## `storage`

| Key | Parser | Format |
| --- | --- | --- |
| `primary_url` | required key, value may be `null` | `postgres://…`, `mysql://…`, or `mariadb://…`. `null` skips straight to SQLite |
| `fallback_sqlite` | required | file path. The parent directory is created on startup |

## `git`

| Key | Parser | Format |
| --- | --- | --- |
| `bare_repos_root` | required key, value may be `null` | directory of bare repos. A shared mount of those repos is a valid value on every machine that can read it. Nested directories are walked. A repo containing `.xmeshignore` is skipped. Each scan keeps at most 200 text files and stops after 8 seconds. A public channel reads that bare repo. A private checkout stays under `project_roots` and is addressed as `local/<name>` |
| `watched_repos` | empty → `[]` | list of `{namespace, local_path, base_branch}`. Diffs are against that ref |
| `project_roots` | empty → `[]` | list of `{path, visibility}`. Each immediate child directory becomes a channel. `visibility` defaults to `private`. `public` publishes the thread to the hub |
| `watch_changes` | empty → `true` | bool. inotify on project roots and bare repos. A change reindexes that tree. Set `false` to keep the startup scan only |
| `harvest_command` | empty → `[]` | argv. The project path is appended. Stdout becomes the chat's project outline. `scripts/harvest-context-cloc.sh` uses `cloc` when it is installed and otherwise runs `scripts/harvest-context.sh` |
| `sandbox_root` | `/var/lib/xmeshd/sandboxes` | disk directory for per-chat git worktrees. A path under `/tmp`, `/dev/shm`, or `/run` is refused. DR-80 adds `exec/<run_id>/` under this root and leaves chat worktrees and Approve on their current paths. DR-82 writes `otsn_script` in that run directory. See [dr-80-81.md](dr-80-81.md) and [dr-82.md](dr-82.md) |
| `verify_command` | empty → `[]` | argv for auto-apply and for `check`. Empty means `check` is not registered |
| `verify_timeout_secs` | `180` | DR-80 `check` timeout under `[git]`. `0` or a value above 300 fails startup. See [dr-80-81.md](dr-80-81.md) |
| `exec_timeout_secs` | `180` | DR-80 `exec` timeout under `[git]`. `0` or a value above 300 fails startup. DR-82 `run_script` uses the same key. See [dr-80-81.md](dr-80-81.md) and [dr-82.md](dr-82.md) |
| `inspect_command` | empty → `[]` | argv. The diff is written to stdin. Stdout lines are findings. `scripts/inspect-diff.sh` prints one lint finding per line and can wrap another command |
| `status_command` | empty → `[]` | argv. Read-only coverage or CI status. `scripts/status-check.sh` reads `XMESH_STATUS_URL` and prints `status:` lines. Findings never disable approve |

```yaml
git:
  bare_repos_root: "/srv/git"
  watch_changes: true
  project_roots:
    - path: "/srv/projects"
      visibility: "private"
  watched_repos:
    - namespace: "app"
      local_path: "/srv/projects/app"
      base_branch: "origin/master"
  harvest_command: ["/usr/local/libexec/xmeshd/harvest-context.sh"]
```

## `models`

When `models.providers` is non-empty, it is the whole provider list. The legacy `gemini:` section is used only when that list is empty.

| Key | Parser | Format |
| --- | --- | --- |
| `default` | empty | `provider/model`. Empty picks the highest coding rank after discovery |
| `embed_provider` | empty | provider id used for embeddings. Empty skips embeddings and retrieval stays lexical |
| `system_prompt` | empty | text prepended to the coding preamble. A general prompt saved in the UI replaces it |
| `roles_dir` | empty → `/etc/xmeshd/roles` | directory of `<role>.md` and the other debate templates |
| `patterns_dir` | empty → `/etc/xmeshd/patterns` | directory of `<role>.j2` IR templates |
| `providers` | empty → `[]` | list of providers, below |
| `providers_file` | empty | optional JSON file of extra providers. See `configs/providers.example.json`. A missing file adds nothing. A provider with no key is skipped unless `auth_optional` is true. `require_bin` omits the provider unless that program is on `PATH` or in `/usr/local/bin`, `/usr/bin`, or `/bin`. The hub serves those models and nodes reach them through the hub, the same way as Gemini. A node that lists the same id runs its own command |
| `sampling.temperature` | unset | sent on chat requests. Unset keeps the built-in 0.2 for OpenAI-compatible and Gemini calls. Unset leaves Ollama on the model file, which is often 0.8. Set `0.2` on an Ollama provider when coding answers wander |
| `sampling.top_p` | unset | sent only when set |
| `sampling.repeat_penalty` | unset | Ollama `options.repeat_penalty` when set |
| `sampling.repeat_last_n` | unset | Ollama `options.repeat_last_n` when set |
| `sampling.frequency_penalty` | unset | OpenAI-compatible `frequency_penalty`, and the same Ollama option, when set |
| `sampling.presence_penalty` | unset | OpenAI-compatible `presence_penalty`, and the same Ollama option, when set |
| `sampling.max_tokens` | unset | OpenAI `max_tokens`, Ollama `options.num_predict`, Gemini `maxOutputTokens` |
| `sampling.num_ctx` | unset | Ollama `options.num_ctx` |
| `sampling.think` | unset | Ollama `think`. `false` is the same switch as `ollama run --think=false`. A provider URL on port 11434 uses the native chat API so this field is sent. Gemini uses it to turn thinking on or off; unset leaves Gemini 4 thinking on |
| `sampling.reasoning_effort` | unset | `none`, `minimal`, `low`, `medium`, `high`, or `xhigh`. OpenAI-compatible `reasoning_effort`. The chat effort menu overrides this. There is no second root-level `reasoning_effort` key |
| `hermes` | unset | Probe the local Hermes API. `false` skips it |
| `hermes_url` | empty | Hermes origin. Empty uses `http://127.0.0.1:8642` |
| `hermes_key_file` | empty | File with `API_SERVER_KEY`. Empty uses `~/.hermes/.env` of the daemon user |
| `sampling.sandbox_tools` | unset | sandbox `check`, `exec`, and `run_script`. Unset means on for a local or mesh-peer model and off for a cloud provider. `true` turns those tools on, including for cloud. `false` turns them off. The chat **tools** checkbox can turn local tools off for one thread. It is hidden for a cloud-only selection and cannot turn cloud tools on |
| `model_sampling` | empty | map of `provider/model` or a model name to the same fields. Exact id wins over the model name. It wins over the provider. The chat checkbox and the effort menu win over this. `allow_tools` defaults to `true`. `false` drops model-emitted tool fences. `sandbox_tools` follows the same overlay |
| `debate_max_rounds` | `0` | extra critique rounds after a multi-model reply. `0` hides the debate checkbox, including when multi is on. The server caps this at 6 |
| `sub_agents` | `true` | a model may delegate one level of subtask. The scheduler can refuse a busy host |
| `autocomplete_model` | empty | `provider/model` for ghost text. Empty uses the index only. See [suggestive-autocompletion.md](suggestive-autocompletion.md) |
| `autocomplete_timeout_ms` | `800` | drops a ghost-text model call. A reply already in flight skips the model |
| `max_inflight` | `4` | agent replies this daemon will run at once, including sub-agents. The scheduler treats a daemon at this number as full |
| `seat_wait_timeout_secs` | `45` | seconds a graph seat waits for a selected model before `[WORKER_UNAVAILABLE]` |

## `idle_jobs`

Configured hub only. Off until `enabled` is true. See DR-73 in [architecture-v2.md](architecture-v2.md).

| Key | Default | Format |
| --- | --- | --- |
| `enabled` | `false` | bool. The timer stays off until this is true |
| `idle_threshold_secs` | `1800` | seconds of operator inactivity required on every known peer |
| `waking_hours` | `"08:00-23:00"` | hub local timezone. Constrains `idle_poke` only |
| `poke_min_secs` | `14400` | lower jitter bound |
| `poke_max_secs` | `36000` | upper jitter bound |
| `red_blue_repos` | `[]` | bare repository names under `git.bare_repos_root` |

`models.seat_wait_timeout_secs` (default `45`) is the graph-seat backoff. It is not an idle key.

## `pricing`

Optional. Omitted means cost `0` and no budget gating. See [dr-85.md](dr-85.md).

| Key | Default | Format |
| --- | --- | --- |
| `rates` | `[]` | list of `{pattern, input_per_1m_usd, cached_prefill_per_1m_usd, output_per_1m_usd}`. `pattern` is a `provider/model` glob |
| `budgets` | `[]` | list of `{scope, window, limit_usd, on_overlimit, fallback_model}`. `scope` is `global`, `backend:<name>`, `actor:<id>`, or `project:<name>`. `window` is `daily`, `monthly`, or `rolling_24h`. `on_overlimit` is `warn`, `downgrade`, or `block` |

```yaml
pricing:
  rates:
    - pattern: "gemini/*"
      input_per_1m_usd: 0.10
      cached_prefill_per_1m_usd: 0.025
      output_per_1m_usd: 0.40
  budgets:
    - scope: global
      window: daily
      limit_usd: 5
      on_overlimit: warn
```

Each provider (`#[serde(default)]` on the whole map, so a short entry is valid):

| Key | Default | Format |
| --- | --- | --- |
| `id` | `""` | short name. The model id is `id/model`. Set this |
| `host` | `""` | label after the model name. Empty uses `id` |
| `kind` | `openai` | `openai`, `openapi`, `openai-compat`, `ollama`, `gemini`, `google`, `script`, or `auto` |
| `base_url` | `""` | HTTP origin. For `openai`, a URL without `/v1` gets `/v1` appended. For `ollama`, `/v1` is stripped. A loopback OpenAI URL is advertised through this node's daemon |
| `exported` | `false` | force advertisement through this node's daemon. Loopback OpenAI providers are exported even when this is unset |
| `api_key_env` | `""` | name of an environment variable, never the key itself |
| `chat_model` | `""` | used when the request does not name a model |
| `embed_model` | `""` | embeddings model |
| `models` | `[]` | extra model names to offer when discovery is off |
| `discover` | `true` | ask the server which models it has |
| `coding_bias` | `true` | prefer names that look like code models |
| `timeout_secs` | `300` | idle time between stream chunks, and the limit for a non-streaming call. Values below 1 are raised to 1 |
| `openapi_url` | `""` | optional OpenAPI document for `kind: auto` |
| `command` | `[]` | `google` only. Argv. The query is written to stdin |
| `user_agent` | `""` | `google` only. Passed to the script as `XMESH_UA` |
| `sampling` | unset fields | overrides `models.sampling` for this provider, one field at a time |
| `max_tokens` | `0` | OpenAI-compatible `max_tokens`, Ollama `num_predict`, Gemini `maxOutputTokens`. `0` omits the field |

```yaml
models:
  default: ""
  embed_provider: ""
  system_prompt: ""
  providers:
    - id: local
      host: local
      kind: auto
      base_url: "http://127.0.0.1:11434/v1"
      api_key_env: ""
      discover: true
      coding_bias: true
      timeout_secs: 300
    - id: google
      host: Google
      kind: google
      discover: false
      command: ["/usr/local/libexec/xmeshd/google-ask.sh"]
      user_agent: ""
      base_url: "https://www.google.com/search?hl=en&q={query}"
      timeout_secs: 40
```

`kind: auto` fetches `openapi_url` when set, then `/openapi.json`, `/swagger.json`, and `/v1/openapi.json`, and otherwise probes `/v1/models` and `/api/tags`. DR-77 also reads `context_window`, `context_length`, and `max_model_len` from that model list when the server publishes them.

DR-79 in [architecture-v2.md](architecture-v2.md) parses these provider keys. `timeout_secs`, `chat_model`, and `sampling.reasoning_effort` stay the live names. `status_poll_path` is joined to that provider's origin. It is never this daemon's `GET /api/status`.

| Key | Default | Format |
| --- | --- | --- |
| `tool_protocol` | `auto` | `auto`, `native`, `fence`, or `off` |
| `tool_probe_ttl_s` | `300` | seconds before a cached fence fallback is probed again |
| `turn_char_budget` | `0` | flight ceiling in characters. `0` derives `flight_chars` from DR-77. A set value is still clamped by that formula |
| `read_max_chars` | `12000` | cap for one tool read. DR-80 `check` and `exec`, and DR-82 `run_script`, use the same cap. See [dr-80-81.md](dr-80-81.md) and [dr-82.md](dr-82.md) |
| `tool_rounds_max` | `8` | follow-up model calls in one reply |
| `tool_calls_per_round` | `6` | lookups executed from one model step |
| `tool_local_timeout_s` | `5` | local read and search |
| `tool_remote_timeout_s` | `60` | MCP, web, and hub proxy |
| `lift_thought_fences` | `true` | lift a thought fence when native `tool_calls` are empty. `false` leaves the fence in the thought on OpenAI SSE |
| `status_poll_path` | empty | optional provider telemetry path. Empty does not poll |

## `gemini` (legacy)

Ignored once `models.providers` is non-empty. Defaults: `chat_model` `gemini-2.5-flash`, `embed_model` `gemini-embedding-001`, `api_key_env` `GEMINI_API_KEY`, `available_models` those two chat names.

| Key | Format |
| --- | --- |
| `chat_model` | model name |
| `embed_model` | model name |
| `api_key_env` | environment variable name |
| `available_models` | list of model names |

## `deploy_pipelines.<name>`

| Key | Parser | Format |
| --- | --- | --- |
| `workdir` | required | absolute directory |
| `command` | required | argv list. The UI sends the pipeline name, not a shell string |
| `use_bwrap` | required | bool |
| `allow_network` | required | bool |
| `git_ref` | empty | recorded when the command is `git push` |
| `git_force` | empty → `false` | the operator marked this pipeline as rewriting remote history |

```yaml
deploy_pipelines:
  run-tests:
    workdir: "/srv/projects/app"
    command: ["cargo", "test", "--offline"]
    use_bwrap: true
    allow_network: false
    git_ref: ""
    git_force: false
```

## `calendar`

Empty means no agenda. When the question mentions a calendar, schedule, meeting, today, or tomorrow, the daemon fetches the feed and adds the next seven days to the prompt. The token stays in the environment.

| Key | Default | Format |
| --- | --- | --- |
| `ics_url` | empty | HTTPS URL of an `.ics` document |
| `token_env` | empty | name of the environment variable that holds a bearer token |

```yaml
calendar:
  ics_url: "https://calendar.example/team.ics"
  token_env: "XMESH_CALENDAR_TOKEN"
```

## `knowledge`

Optional. DR-87 stays inactive until `repo_dir` is a non-empty path. See [dr-87.md](dr-87.md). Nested environment keys use `__`, for example `XMESHD_KNOWLEDGE__REPO_DIR`.

| Key | Default | Format |
| --- | --- | --- |
| `repo_dir` | unset | local Git checkout or plain markdown directory |
| `enabled` | true when `repo_dir` is set | `false` keeps DR-87 inactive |
| `sync_mode` | `manual` | `manual`, `pull_only`, or `pull_rebase_push` |
| `sync_interval_secs` | `0` | node-local timer. `0` turns the timer off |
| `remote_name` | `origin` | used only when `repo_dir` has `.git` and that remote |
| `auto_commit_approved` | `true` | `false` forces `sync_mode` to `manual` |
| `max_injected_cards` | `4` | prompt card cap |
| `max_injected_chars` | `2400` | prompt character cap |

```yaml
knowledge:
  repo_dir: "/var/lib/xmeshd/knowledge"
  enabled: true
  sync_mode: "pull_only"
  sync_interval_secs: 300
  remote_name: "origin"
  auto_commit_approved: true
  max_injected_cards: 4
  max_injected_chars: 2400
```

## `adapt`

Empty means learned notes and exemplars do not age. `learned_half_life_days` above zero halves a note's utility after that many days from `updated_at_ms`. A score below -3 is already omitted. See [adaptation.md](adaptation.md).

| Key | Default | Format |
| --- | --- | --- |
| `learned_half_life_days` | `0` | number of days |

## `mcp`

| Key | Default | Format |
| --- | --- | --- |
| `code_rag_url` | empty | streamable HTTP MCP URL, including the path. Empty disables `search_code` |

```yaml
mcp:
  code_rag_url: ""
```

## `browse`

Empty `searx_url` keeps the DuckDuckGo HTML search. A set origin is requested as `/search?format=json`. If that request fails, the daemon falls back to DuckDuckGo.

```yaml
browse:
  searx_url: "http://search.example:8088"
```

## Secrets

| Secret | Where it lives |
| --- | --- |
| API keys | The environment variable named by `api_key_env`. OpenRC can export it from `/etc/conf.d/xmeshd`, which is not part of the repo |
| Database password | The URL in `/etc/xmeshd/local.yaml`, or `XMESH_DATABASE_URL` for the provision script |
| HMAC key | The file named by `hmac_secret_path`, mode `0640`, group `xmeshd` |
| Role bootstrap | `XMESH_DB_USER`, `XMESH_DB_PASSWORD`, `XMESH_DB_NAME` consumed by `db/init_postgres.sh` and `db/init_mysql.sh` |

Do not put those values in example YAML, SQL, or scripts. The provision scripts refuse to invent a database password: without `XMESH_DATABASE_URL` the hub uses SQLite.

## Environment overrides

Any YAML field can be overridden without editing the file:

```sh
XMESHD_NODE__ID=build-2
XMESHD_NODE__HTTP_ADDR=127.0.0.1:8080
XMESHD_MODELS__DEFAULT=local/example-model
XMESHD_SCHEMA=1
```

`xmeshd models <base_url>` probes a server and prints the detected kind, each model, and its coding rank. It does not read `/etc`.
