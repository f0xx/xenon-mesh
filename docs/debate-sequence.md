# Common debate graph

GitHub-compatible Mermaid sequence for one coding task. Host labels match [lab-topology.md](lab-topology.md). Model and backend names stay as assumed for this graph.

The common order is architect, then coder, then assistant. A single task runs 4 to 6 rounds. Round 0 builds the project context once. Later rounds keep that system text and send the rolling state.

```mermaid
sequenceDiagram
  autonumber
  actor User
  participant Thin as thin-client
  participant Keeper as lab-keeper coordinator
  participant Arch as review-desk architect
  participant Coder as fast-coder
  participant Assist as assist-node

  User->>Thin: open public task, roles graph, 4 to 6 rounds
  Thin->>Keeper: delegate graph
  Keeper->>Keeper: snapshot repo rules, pin tree, build round-0 context

  loop rounds 1 to N, N is 4 to 6
    Keeper->>Arch: architect / reviewer seat<br/>ollama on review-desk
    Arch-->>Keeper: critique, open issues, verdict
    Keeper->>Coder: coder seat<br/>fermion / neutrino-2
    Coder-->>Keeper: unified diff
    Keeper->>Assist: assistant seat<br/>ollama qwen3:1.7b
    Assist-->>Keeper: brief, fill-in, compaction
    Keeper->>Keeper: keep accepted diff, delta, open issues
  end

  Keeper-->>Thin: stored replies and status
  Thin-->>User: debate transcript
```

## Seat mapping

| Order | Seat | Ephemeral host | Backend | Model |
| --- | --- | --- | --- | --- |
| 1 | architect | `review-desk` | ollama | qwen4.0 |
| 2 | coder | `fast-coder` | fermion | neutrino-2 |
| 3 | assistant | `assist-node` | ollama | qwen3:1.7b |

`assist-node` also serves embeddings (`mxbai-embed-large`). Embeddings are not a debate seat. `thin-client` stays the operator UI. `lab-keeper` stays the 24/7 coordinator and bare-repo holder.

A `code` graph may stop early on consensus with nothing left open. The assumed run here is the common 4 to 6 round pass of architect, coder, assistant.
