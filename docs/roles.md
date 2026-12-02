# Roles

A node is not one job. It advertises a weight for each role it can hold. The heaviest weight across the lab is the preferred seat for that role. A model can still be asked directly with `@provider/model` or pinned for one turn with `@provider/model:role`.

| Role | What it does | Lab weight, heaviest first |
| --- | --- | --- |
| `hub` | Public repositories, CLI tools, cloud models, web search | Hub |
| `reviewer` | Criticism against a checklist. No full implementation | creative, then huge |
| `architect` | Supervises the thread: open issues, one `agent` fence at a time, stop when the list is empty | creative |
| `coder` | The unified diff | huge, then creative |
| `assistant` | Fill-in-the-middle, embeddings, and the compacted brief | the assistant node |

Weights live on the node, under `node.roles`. A missing list means the model name is the only hint (`coder` in the id, `phi` or `mistral` for a reviewer, `embed` / `1.5b` for an assistant, a cloud CLI for the hub). The first reviewer in a debate becomes the architect so one seat supervises.

## Round 0 and after

Round 0 builds the project context once: system prompt, path index, and the files the question already retrieved. That text stays the system message.

Every later round, and each coder or reviewer call inside it, receives a rolling state instead of the chat log:

```text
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

`<think>` blocks are dropped. A reply is read as three sections: `### CRITIQUE` (at most five bullets), `### PATCH` (the latest diff, which replaces the one before it), and `### VERDICT` (`CONSENSUS:` or `REJECT:` plus one line). Odd rounds are the architect and the reviewers. Even rounds are the coders. The debate stops when the open list is empty, or when the round cap is hit.

The wording for each role is `patterns/coder.md`, `patterns/reviewer.md`, `patterns/architect.md`, `patterns/assistant.md`, and `patterns/hub.md`. Those files are compiled into the binary. A role preamble is appended to the system text for that seat. It does not replace the project context.

## Votes

A `REJECT` writes an avoid vote on the candidate reply. A `CONSENSUS` writes a useful vote on it. The note starts with `debate:`. The pair is the same record a Useful or Avoid click writes, so the rejected diff can be exported for training. The daemon still does not train.

## What the supervisor does not do

The architect does not reindex the repository and does not open a fresh dispute for every sentence. It keeps the open list, asks one coder model through an `agent` fence when the checklist says so, and ends the thread when the verdict is consensus. The assistant's compaction is the rolling state above. The weak node serves embeddings and the small coder. It is not sat in every round.
