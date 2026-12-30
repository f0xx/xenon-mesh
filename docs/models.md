# Model providers

The daemon talks to models over HTTP. A provider is one host plus the model names it serves. Chat requests name a model as `provider/model`. The same model name on two hosts stays two choices, labeled `model : host`. A bare name is used only when exactly one configured host serves it. A node with `node.master_http` takes the hub's catalog and sends each completion to the hub as its own request. The hub drops its provider lock before the HTTP call, so one slow host does not pause chats aimed at another host.

A Gemini provider is announced by the hub under the hub's own node id, with `proxied: true`. The API key stays on the hub. Nodes select `gemini/<model>` and the hub performs the call. The menu groups those models under the hub so they are not sorted to the bottom of a flat list.

## DR-18. Kinds

| `kind` | Protocol | Discovery | Embeddings |
| --- | --- | --- | --- |
| `openai`, `openapi`, `openai-compat` | `POST {base}/chat/completions` and `POST {base}/embeddings`. `{base}` is the root ending in `/v1` | `GET {base}/models` | `data[0].embedding` |
| `ollama` | `POST {root}/api/chat` and `POST {root}/api/embed` | `GET {root}/api/tags` | `embeddings[0]` |
| `gemini` | Generative Language API, `generateContent`. The key is sent as `x-goog-api-key`, not in the query string. A 503 is retried a few times | Configured list only | `embedContent` |
| `google`, `web` | Runs `command`. The query is stdin. `user_agent` and `base_url` (the search URL, with `{query}`) are exported as `XMESH_UA` and `XMESH_SEARCH_URL`. The script in `scripts/google-ask.sh` is the page client | Configured list only | None. No repository source is attached |
| `script` | Runs `command`. Stdin is JSON (`model`, `system`, `messages`). `XMESH_API_KEY`, `XMESH_BASE_URL`, and `XMESH_MODEL` are set. `scripts/providers/gemini.sh` and `scripts/providers/openai-chat.sh` are the vendor HTTP | Configured list only | None |
| `auto` | Probe, then one of the rows above | Same as the detected kind | Same as the detected kind |

A local Hermes agent is detected when `GET /health` on `models.hermes_url` (default `http://127.0.0.1:8642`) answers and the daemon user can read `API_SERVER_KEY` from `models.hermes_key_file` or `~/.hermes/.env`. The key is not stored in the repo. The provider speaks the OpenAI chat API, including streaming. The menu id is `{node}/hermes-agent`, labeled `hermes-agent : {node}`, so two machines can both offer Hermes in one debate or role graph. A finished reply is stored under that same id. The node that runs Hermes performs the call. The hub lists that id from the node's load report and forwards the completion to the node. The node id is also the Ollama provider id, so `creative/hermes-agent` is not treated as a model on that Ollama host. The forward uses the node's discovered HTTP address. An IPv6 address is written in brackets. `models.hermes: false` skips the probe. Hermes has no separate role.

An Ollama `/api/chat` stream reads `message.thinking`, and `message.reasoning` when thinking is absent. Native `message.tool_calls` are assembled the same way as OpenAI tool calls. If that stream ends with tool calls and no visible text, the daemon turns those calls into lookup fences so the chat loop can run them instead of storing an empty reply. The finish log names `done_reason`, visible chars, thought chars, and whether calls were present.

A loopback OpenAI provider, such as `fermion` serving `neutrino-2`, is advertised the same way. The menu id stays `fermion/neutrino-2`. The owning node probes `GET /v1/models` at startup and on `/api/model-status`. The hub copies that status from the owning node and forwards completions to that node's daemon. Loopback Ollama stays on the existing host catalog and is not exported a second time.

`auto` looks for an OpenAPI document and reads `paths`:

- a path containing `chat/completions` selects `openai`
- otherwise a path containing `/api/chat` selects `ollama`
- if no document is published, `GET /v1/models` then `GET /api/tags` decide

Ollama 0.40 publishes the OpenAI routes and does not publish an OpenAPI file, so `auto` and `openai` both land on `/v1`. Native `ollama` remains available when you want `/api/chat` specifically. Streaming thinking models report text in `delta.reasoning` (OpenAI) or `message.thinking` (native). The UI shows that as a thought trace. The answer is stored as the message text. The thought is stored beside it and shown again after the reply finishes. Later turns send only the answer, so the thought stays visible to the operator and stays out of the thread context.

Images are sent as OpenAI `image_url` parts. Other attachments are decoded and inlined as text when they are valid UTF-8.

## DR-19. Coding priority

If `chat_model` is empty and `coding_bias` is true, discovery sorts names and picks the highest rank:

| Substring | Rank |
| --- | --- |
| `coder` | 100 |
| `code` (and not `coder`) | 50 |
| `instruct` | +10 |
| `reason`, `think`, or `-r1` | +5 |

`models.default` wins when it is set. The UI lists every discovered model with the coding models first. A chat with no saved choice uses that default. The last model chosen in a channel and thread is stored on that node and restored when the chat is opened again. The multi switch next to the model list asks every selected model; each reply is stored on its own and they are not merged, so they can disagree. Fallback after a 404, 429, or 5xx tries at most two more names from the same provider. Authentication failures and connection failures do not fall through.

## Sampling

`models.sampling` sets `temperature`, `top_p`, `repeat_penalty`, `repeat_last_n`, `frequency_penalty`, `presence_penalty`, `max_tokens`, `num_ctx`, `think`, and `reasoning_effort`. A provider's `sampling` overrides one field at a time. `model_sampling` overrides that for one model id or model name. The think checkbox and the effort menu on a chat override the config for that chat. `reasoning_effort` is `none`, `minimal`, `low`, `medium`, `high`, or `xhigh`. It is sent as OpenAI `reasoning_effort`. A Hermes call also sends it in `model_options`. On Ollama and Gemini, a set effort turns thinking on unless the effort is `none`, and an explicit `think` still wins. `think: false` is sent as Ollama's `think` field, the same switch as `ollama run --think=false`. A provider whose URL uses port 11434 is called on `/api/chat` so that field and the Ollama options are actually delivered. OpenAI-compatible and Gemini calls use temperature 0.2 when it is unset. An Ollama request omits `temperature` when it is unset, and the server then uses the model file. That file is often 0.8, which is loose for coding. Set `temperature: 0.2` on the Ollama provider to override it for these chats without editing the model file.

`repeat_penalty` is sent only to native Ollama, as `options.repeat_penalty`.

## External providers

`models.providers_file` points at a JSON object whose keys are provider ids. The shape matches `configs/providers.example.json`: `type` `openai_chat`, `base_url`, `models`, `api_key` or `api_key_env`, and `auth_optional`. A placeholder key (`PASTE_…`) or an empty key drops that provider unless `auth_optional` is true. `api_key_env` keeps the provider only when that variable is set at startup. Providers loaded this way are not written into the source tree. On the hub they are proxied: a node selects `provider/model` and the hub performs the call, the same as Gemini.

## DR-20. Embeddings are optional

Set `embed_model` (and `embed_provider` when it is not the first provider that has one) to turn embeddings on. The hub indexer stores a vector beside each changed file and paces itself only when a vector came back.

If the server answers that embeddings are disabled, the process stops calling that endpoint and ranks chunks by token overlap instead. Overlap counts the file path, so a question that names `executor` still selects `src/executor.rs`.

To enable embeddings on an Ollama server that was started without them, restart it with `--embeddings` and set `embed_model` to a model that supports the call. Until then, leave `embed_model` empty.

## DR-21. What the model is told

The system text is, in order:

1. `models.system_prompt`, when set. A general prompt saved from the UI replaces this text for later turns
2. A short coding preamble that names the channel and asks for a single unified diff when code changes
3. DR-83 repository rules from root `AGENTS.md` and `.xmeshd.rules`, when those files load from the turn-start tree. See [dr-83.md](dr-83.md)
4. On the IR path, the IR slice. On the fallback path, pinned notes and `@diff:` snapshots, then learned notes and exemplars, then a path index of the associated project, plus overview files, then a first slice of ranked source. A question about code uses the full budget: 6 chunks and 12,000 characters on a local model, 10 chunks and 64,000 on Gemini. Other questions use half of that, so a local model still has room for the chat. A file the question names is boosted ahead of a looser token match. A question that shares no tokens with the source still receives that outline. `git.harvest_command` replaces the built-in walk with a script; the project path is the last argument. A `google` model receives a one-line note and a short summary of the chat instead of source.

The model can ask for the rest. A reply that ends with a `read` fence (`path` or `path:start-end`), a `grep` fence (a substring, not a regular expression), a `list_files` fence, a `web` fence, a `fetch` fence, or an `agent` fence is not stored as the final answer. The same loop also accepts an XML tool call, including `<tool_call><function=list_files>` and a `grep` parameter named `substring`. A thought that holds only that fence or XML call is lifted into the reply when the visible text asked for no tool. The daemon runs up to six lookups, then calls the model again. `read` refuses `..` and absolute paths and returns numbered lines from the channel's indexed files. `grep` returns at most 40 matching lines. After eight follow-up calls, if the model still asks for a lookup or only promises more reading, the daemon makes one last call with tools off and asks for the finished answer from the results already in the thread. If that call still has no answer, the daemon stores the tool trace and `[lookup stopped]`. After a tool round, a short reply that only says the reading will continue, and that asks for no file, is not stored as the final answer. The daemon asks the model to emit the next `read` or `grep` requests. After the second follow-up, a native tool result also tells the model to write the finished answer when no further file is required. A code question whose first reply has no lookup fence and no diff is given one lookup anyway: a path named in the question is read, otherwise the longest identifier is grepped. DR-75 through DR-79 in [architecture-v2.md](architecture-v2.md) add native `tool_calls` as a second dialect of this loop. Each native call receives its own lookup body, with the pinned tree oid attached. Gemini, script, and Ollama stay on fences.

DR-80 and DR-81 in [dr-80-81.md](dr-80-81.md) land a tighter sandbox and a unified tool registry. DR-82 in [dr-82.md](dr-82.md) lands `run_script`. DR-84 in [dr-84.md](dr-84.md) adds a roles-graph audit block after the rolling candidate when a later seat is eligible to approve or reject that patch. Canonical names for the earlier tools stay `read_range`, `symbol_search`, `text_search`, `semantic_search`, `web`, and `fetch`. Landed additions are `list_files` and `git_diff`, plus `check`, `exec`, and `run_script` when the access table and the startup probe allow them. Those sandbox tools default on for a local or mesh-peer model of any role, and off for a cloud provider unless config sets `sandbox_tools: true`. DR-87 in [dr-87.md](dr-87.md) lands `knowledge_search` and `propose_knowledge`.

An `agent` fence delegates one subtask. The first line is `provider/model` and the rest is the task. `models.sub_agents` defaults to on. The daemon asks the scheduler before it runs the task. Each daemon publishes how many agent replies it is already running, its cap (`models.max_inflight`, default 4), the model ids it serves, and whether tokens are still arriving. The hub stores those reports. A daemon with no hub uses its own number. A report older than 12 seconds is ignored. A host that is still reporting and has produced no token for 30 seconds is stalled and is skipped. The scheduler sends the task to the least busy daemon that advertised that model and still has room. If nobody advertised it, the local daemon takes it while it is under its own cap and is not stalled. A full host is a refusal, and the supervisor is told so it can continue. This is not a vote, and it is not a GPU reading: the number is in-flight replies on that daemon, plus the token gap. See [journal.md](journal.md). The sub-agent does not delegate further. Its reply is stored under its own model id. Stopping the supervisor does not abort a sub-agent that has already started. The lead model already receives that reply as a tool result. The thread and `GET /api/events` also record `subagent.completed` with the target `node/model`, line count, status, and the reply.

`models.model_sampling.<model>.allow_tools` defaults to `true`. `false` drops model-emitted tool fences. A path named in the operator prompt still enters `IrContext` through the daemon's named-file lookup before the model runs.

Web search uses `browse.searx_url` when it is set (`GET /search?format=json`). A failure, or an empty setting, uses the DuckDuckGo HTML page.

A running reply can be steered. `POST /api/chat/steer` queues a clarification for every model still preparing or generating in that channel and thread. The reply is registered before context is built, so a clarification typed during "Building context..." is part of the first call. A clarification that arrives while a model call is already in flight waits for that call to finish, then reuses the system context already built. It does not retrieve the project again. At most four clarifications are applied. A public turn that opens a new thread still accepts a steer addressed to the thread the message was sent from. `POST /api/chat/cancel` with `{channel, thread, model}` stops that model. The timer in the UI stops only after the daemon confirms, and the stored reply is marked `[cancelled]`. Another model in the same turn keeps going. A user message is not cancellable.

Gemini calls `generateContent` on `v1beta`. Current model ids look like `gemini-4-*`. A `gemini-4` id asks for thoughts and reserves 8192 output tokens so the thought trace does not consume the whole reply. The Interactions agent endpoint is a separate hosted sandbox; it does not see this lab's repositories, so it is not the coding path.

A provider with `kind: script` runs `command` and leaves the vendor HTTP in that script. The daemon writes JSON (`model`, `system`, `messages`) to stdin and sets `XMESH_API_KEY`, `XMESH_BASE_URL`, and `XMESH_MODEL`. Stdout is the reply. A line `XMESH_DELTA ` is one streamed piece. `scripts/providers/gemini.sh` and `scripts/providers/openai-chat.sh` are the two shapes. Keys stay in the environment named by `api_key_env`.

A selected model is not replaced when it fails. A 500 or an empty reply stays on that model and is stored as an error. The previous sibling fallback was answering as a model nobody selected and loading a second set of weights onto a full GPU.

A reasoning model often hides ```read and ```grep fences in its private trace. Those fences are copied into the visible reply so the daemon can fetch the file. The prompt ends by telling the model to ask for a missing file instead of inventing one.

Roles stored in history are the literal author (`user` or `provider/model`). They are mapped per protocol: Gemini wants `user` and `model`, and consecutive turns of the same role are merged; OpenAI-compatible and Ollama want `user` and `assistant`. A non-generic author is prefixed on the Gemini turn so the collapsed role still shows who spoke.

A message can name its audience with `@`. Typing `@` in the composer lists matching models and node names; Enter or Tab inserts the highlighted one. `@provider/model` asks that model only. Several model tags ask each tagged model. No model tag, with agentic review on, asks every model selected in the list. `@nodename` does not pick a model. On that node's own screen the mention is bold on a red background and a dismissible notice opens with the thread. On any other screen the same mention is bold only.

The debate checkbox is stored with the thread. Leaving the thread and coming back keeps it. Turning multi off hides the box and does not clear the stored choice.

A code question against a Git repository is answered from a role-sized slice of the blob index: signatures for an architect, numbered spans for a coder, contracts for a reviewer. The bytes travel as a zstd protobuf; the node renders them. `git apply` rewrites hunk headers that do not match the file, copies missing edge context from the file, and refuses an anchor that is missing or ambiguous. See [ir.md](ir.md).

When `models.debate_max_rounds` is greater than 0 and the UI debate box is checked, the selected models answer in parallel (round 0, full project context) and then take turns. On a repository channel, odd rounds are the architect and reviewers and even rounds are the coders. On a free-style channel, every selected model speaks in every later round. Each later round keeps the round-0 system text and sends only the rolling state: the current diff, a short delta of the previous round, and the open issues. Replies are read as `### CRITIQUE`, `### PATCH`, and `### VERDICT`. A new patch replaces the previous one. `CONSENSUS` clears the open issues and upvotes the candidate. `REJECT` downvotes it and carries the critique forward. The patterns live in `patterns/`. `@provider/model:role` pins a model to a role for that turn. A debate verdict is stored as the same vote a Useful or Avoid click writes. See [roles.md](roles.md) and [adaptation.md](adaptation.md).

A `script` provider named `copilot` starts a GitHub Copilot cloud-agent task (`POST /agents/repos/{owner}/{repo}/tasks`). The token is `GITHUB_TOKEN` in the daemon environment, or a logged-in `gh` when that command is on `PATH`. `XMESH_GITHUB_REPOS` is `channel=owner/repo` pairs. The task runs on GitHub and does not change the local branch.

`codex`, `aichat`, and `gemini-cli` are the same kind of provider. Each is listed only when `require_bin` is found on `PATH` or in `/usr/local/bin`, `/usr/bin`, or `/bin`. `scripts/providers/codex.sh` runs `codex exec` read-only and ephemeral. `scripts/providers/aichat.sh` runs `aichat --no-stream`. `scripts/providers/gemini-cli.sh` runs `gemini` headless in plan mode. A host without that binary does not show the model. A host that has it runs the binary locally. None of the three becomes the default coder.

## DR-22. Probe

```sh
xmeshd models http://127.0.0.1:11434
```

Prints JSON: `kind`, `suggested_default`, and `models[]` with `coding_rank`. Use the suggested id as `models.default` only in local configuration.

`GET /api/config` lists each selectable model as a `models[]` entry. DR-77 adds optional `context_window` on that entry so a node can read the discovered window without falling back to 8,192 when the hub already knows it. An exported loopback model carries the owning node's discovered window.

`GET /api/model-status` probes each provider. Ollama is asked for `/api/tags`. An OpenAI-compatible host is asked for `/v1/models`. A script provider is up when its command exists. A name the host lists is `up`. A name missing from a successful list is `down`, including a configured name that discovery kept so it stays visible. A probe that fails is `unknown`. The result is cached for 30 seconds. A node copies the hub's status for proxied models.

This daemon also serves the OpenAI routes on the UI port: `/v1/models`, `/v1/chat/completions`, `/v1/completions`, `/v1/embeddings`, and `/v1/responses`. `scripts/openai-api-test.sh` checks the JSON shapes against a running daemon.
