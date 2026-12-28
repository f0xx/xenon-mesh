# Lab topology

GitHub-compatible Mermaid map of the private lab. Host labels are ephemeral. Model and backend names stay as they run. Addresses stay out of this record.

```mermaid
flowchart LR
  thin["thin-client<br/>xmeshd: node / UI thin client<br/>env: laptop PC<br/>cpu: i7-1165G7, 8 threads<br/>gpu: Iris Xe<br/>ram: 15.3 GiB<br/>backends: hermes, aichat, gemini<br/>models: hub catalog"]
  keeper["lab-keeper<br/>xmeshd: hub + coordinator<br/>env: xen dom0<br/>cpu: i7-3820, 8 threads<br/>gpu: GeForce 210<br/>ram: 14.6 GiB<br/>backends: gemini, google, aichat, cli, codex<br/>models: gemini-4-*, search<br/>holds bare git repos"]
  coder["fast-coder<br/>xmeshd: coder<br/>env: laptop PC<br/>cpu: i7-10870H, 16 threads<br/>gpu: RTX 3070 8 GiB<br/>ram: 31.1 GiB<br/>backends: fermion, ollama, hermes<br/>models: neutrino-2, qwen3.5"]
  review["review-desk<br/>xmeshd: architect / reviewer<br/>env: laptop PC<br/>cpu: Ultra 9 185H, 22 threads<br/>gpu: Intel Arc<br/>ram: 30.7 GiB<br/>backends: ollama, hermes<br/>models: qwen3:14b, qwen3-coder:30b"]
  assist["assist-node<br/>xmeshd: assistant<br/>env: laptop PC<br/>cpu: i5-7300U, 4 threads<br/>gpu: GeForce 940MX 2 GiB<br/>ram: 15.2 GiB<br/>backends: ollama<br/>models: qwen3:1.7b<br/>embeddings: mxbai-embed-large, nomic-embed-text"]

  thin -->|"HTTP/HTTPS UI, public chat delegate"| keeper
  keeper -->|"internal complete, graph relay"| thin
  thin -->|"gRPC sync, load, pulse"| keeper
  keeper -->|"gRPC replies, catalog, public history"| thin

  coder -->|"gRPC sync, load reports"| keeper
  keeper -->|"internal complete for coder seat"| coder
  review -->|"gRPC sync, load reports"| keeper
  keeper -->|"internal complete for architect/reviewer seat"| review
  assist -->|"gRPC sync, load, embeddings"| keeper
  keeper -->|"internal complete for assistant seat"| assist

  thin -.->|"private chat stays local"| thin
  coder -.->|"private repo reads stay local"| coder
  review -.->|"private repo reads stay local"| review
  assist -.->|"private repo reads stay local"| assist
```

## Seats

| Ephemeral host | xmeshd role | Environment | Frequent models |
| --- | --- | --- | --- |
| `thin-client` | node UI | laptop PC | hub catalog, local Hermes |
| `lab-keeper` | hub, coordinator | xen dom0 | Gemini, Google search, CLI |
| `fast-coder` | coder | laptop PC | `fermion` / `neutrino-2`, Ollama `qwen3.5` |
| `review-desk` | architect, reviewer | laptop PC | Ollama `qwen3:14b`, `qwen3-coder:30b` |
| `assist-node` | assistant, embeddings | laptop PC | Ollama `qwen3:1.7b`, `mxbai-embed-large` |

A public or shared chat opened on `thin-client` runs on `lab-keeper`. The coordinator reads bare repositories there and relays the seat call to the node that holds the model. A private chat stays on the node that owns the repository.

See [debate-sequence.md](debate-sequence.md) for the common graph order.
