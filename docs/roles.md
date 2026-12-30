# Roles

A node is not one job. It advertises a weight for each role it can hold. The heaviest weight across the lab is the preferred seat for that role. A model can still be asked directly with `@provider/model` or pinned for one turn with `@provider/model:role`.

| Role | What it does | Lab weight, heaviest first |
| --- | --- | --- |
| `hub` | Public repositories, CLI tools, cloud models, web search | Hub |
| `reviewer` | Criticism against a checklist. No full implementation | creative, then zenbook-ux582l |
| `architect` | Supervises the thread: open issues, one `agent` fence at a time, stop when the list is empty | creative |
| `coder` | The unified diff | zenbook-ux582l, then creative |
| `assistant` | Fill-in-the-middle, embeddings, and the compacted brief | the assistant node |

Weights live on the node, under `node.roles`. A missing list means the model name is the only hint (`coder` in the id, `phi` or `mistral` for a reviewer, `embed` / `1.5b` for an assistant, a cloud CLI for the hub). The first reviewer in a debate becomes the architect so one seat supervises.

## Round 0 and after

Round 0 builds the project context once: system prompt, path index, and the files the question already retrieved. That text stays the system message.

Every later round, and each coder or reviewer call inside it, receives a rolling state instead of the chat log:

```text
[ACCEPTED_DIFFS]
```diff
...patches already accepted in this graph...
```

[CURRENT_CANDIDATE_DIFF]
```diff
...latest patch only...
```

[PREVIOUS_ROUND_DELTA]
- [reviewer]: REJECT: parse_header has no overflow check
- [coder]: previous patch superseded

[OPEN_ISSUES]
- parse_header overflow
```

`<think>` blocks are dropped, including a leftover `</think>` with no opening tag. A reply is read as three sections: `### CRITIQUE` (at most five bullets), `### PATCH` (the latest diff, which replaces the one before it), and `### VERDICT` (`CONSENSUS` or `REJECT`, with or without a colon). The first of those two words in the verdict section wins. A later mention of the other word does not override it. Odd rounds are the architect and the reviewers. Even rounds are the coders. A code graph stops early when a seat returns consensus with nothing left open. A debate graph stops only when every seat in the pass agreed, or when the round cap is hit.

## Roles graph

With multi and debate on, **roles graph** keeps that alternating debate and adds a second mode. Each selected model is given one role from the node config (`coder`, `reviewer`, `assistant`, and the other seats the config already names). The default pipeline is reviewers, then coders, then assistants. Empty steps are skipped, so a graph of only coders starts at the coders.

The seats speak one at a time in that order. They do not answer together. The order is the pipeline, not the model menu. A name that sorts first in the menu does not speak first unless the pipeline puts it first. Each round opens a new reply card for that seat. The page does not reuse the previous round's card for the same model. A reject does not end the pipeline. The assigned models and the step order are copied at the start of the debate and are not swapped if a seat fails.

The default panel opens three steps: reviewer, coder, assistant. `(+)` and `(-)` add or remove a step so a thread can run two distinct roles, or more distinct roles. A role listed twice stays refused. The same model may be assigned to more than one role. Later seats in one graph also receive `[ACCEPTED_DIFFS]` for files and patches already accepted in that graph, kept ahead of older prose under the role character budget. Unresolved items stay in `[OPEN_ISSUES]`. A `code` graph still stops when any seat returns consensus with nothing open. A `debate` graph (`free` / `free/…`) still waits for every seat in the pass.

A channel named `free` or `free/…` is debate mode. Debate mode does not extract a patch and does not run hunk alignment. A debate graph ends only when every seat in the current pass reached consensus and nothing is left open, or when the round cap is hit. A code graph stops early when a seat returns consensus with nothing left open. A code-channel roles graph with at least two seats runs the DR-84 audit loop: auto-apply stays off, a later seat may `PATCH_APPROVE` or `PATCH_REJECT` the rolling candidate, and a successful approve commits onto `agent/` or `feature/`. See [architecture-v2.md](architecture-v2.md) and [dr-84.md](dr-84.md).

The status bar shows the coordinator and its internals on the first line, and the current round, turn, `[node/model]` seat, timers, and that worker's hardware on the second line while the pipeline is running. The pipeline panel has a Minimize button. Minimized, it stays one line with Restore, and the seats, rounds, presets, and YAML stay hidden until Restore. The choice is remembered in this browser. Each step has a model combobox. The list is every model this node can call, so a step is not stuck on the one model selected in the multi box. An empty step shows "choose a model…" instead of staying blank. Reordering the steps is the graph. A role listed twice is rejected, because that would be a second cycle. The only loop is the return to the first step. The rounds box starts from `debate_max_rounds` and a different number on that box is the cap for this thread, up to 20. The pipeline is stored as YAML on the thread, including that round count. A named pipeline can be saved and chosen again in another thread.

The wording for each role is `patterns/coder.md`, `patterns/reviewer.md`, `patterns/architect.md`, `patterns/assistant.md`, and `patterns/hub.md`. Those files are compiled into the binary. On startup the daemon copies a missing file into `/etc/xmeshd/roles`. A file already there is left alone when it differs from the last shipped copy. An unedited older shipped copy is replaced when the binary carries a newer one. The same rule installs the IR `.j2` files into `/etc/xmeshd/patterns`. `models.roles_dir` and `models.patterns_dir` can point those directories elsewhere.

Load order for a role seat is: compiled-in default, then the file in the roles directory, then a non-empty Role prompt saved in the UI. The coding preamble, tool reminder, seat line, and DR-84 audit wording follow the same file rule from `coding.md`, `tools.md`, `seat.md`, `audit.md`, and `audit-eligible.md`.

A role preamble is appended when the roles graph is on, or when debate is on for a repository channel. It does not replace the project context. A free-style chat, meaning a `free` / `free/…` channel or a channel with no repository, gets no compiled role text, no coding preamble, and no audit wording unless the operator saved a prompt in the UI. Empty Custom/General prompts stay empty. A free-style debate still assigns internal seats, and every selected model speaks in every later round. The odd-round architect/reviewer split and the even-round coder split stay on repository debates.

A later message can move a model to another role. `@model:role` does that, and so does “you are the orchestrator” (or coder, reviewer, assistant, hub) in the same message. That turn's system text says the new role replaces the earlier one. The right-hand prompt pane can replace the general prompt, the machine prompt, the chat prompt, one role template, or the next message only. Saved prompts stay in this node's database and can be selected again. See [data-and-api.md](data-and-api.md).

## Votes

A `REJECT` writes an avoid vote on the candidate reply. A `CONSENSUS` writes a useful vote on it. The note starts with `debate:`. The pair is the same record a Useful or Avoid click writes, so the rejected diff can be exported for training. The daemon still does not train.

## What the supervisor does not do

The architect does not reindex the repository and does not open a fresh dispute for every sentence. It keeps the open list, asks one coder model through an `agent` fence when the checklist says so, and records consensus when the list is empty. A debate graph still waits until every seat in the pass has agreed, or until the round cap. A code graph may stop earlier. The assistant's compaction is the rolling state above. The weak node serves embeddings and the small coder. It is not sat in every round.
