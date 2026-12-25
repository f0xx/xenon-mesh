# Execution journal

A model can spend a long time on a diff and then lose it when the hub link drops, or the daemon can sit for a minute on a host that has already gone away. The journal keeps the finished reply on the node that ran it, and the scheduler treats a quiet host as down after a short lease.

## DR-50. Local outbox

Each reply has an attempt id, the BLAKE3 of the node, channel, thread, model, round, and attempt number. The same inputs always produce the same id, so a restart sends the same work again.

The row moves through four stages in the node's own database:

| Stage | Meaning |
| --- | --- |
| `claimed` | This process took the round. The lease is 12 seconds and is extended while a reply is in flight. |
| `inference_done` | The model text is on disk. Nothing has been asked to accept it yet. |
| `acked` | The text is in the thread. |
| `stale` | A newer attempt owns the round, the call was cancelled, or the claim expired before a reply existed. |

A heartbeat every 4 seconds extends claims that are still running. On startup a claim whose lease has expired becomes `stale` and is not sent to a GPU again. An `inference_done` row is sent again. `POST /api/internal/journal` on the hub accepts the same attempt id once and returns the sequence it already stored. A later attempt for the same channel, thread, round, and role replaces it. An earlier attempt is answered `stale` and the node drops that row.

A private thread is accepted into the local database. A public thread is accepted on the hub, and the node keeps a copy at the hub's sequence.

## DR-51. Short leases

Daemons still publish load at `/api/internal/load`. The report adds the replies in flight, the last time a token arrived, and whether that gap has reached 30 seconds. While a reply is running, the same report is sent every 4 seconds.

A report older than 12 seconds is not a living host. A host that is still reporting and has not produced a token for 30 seconds is stalled. The scheduler skips a stalled host. If every host that advertised the model is stalled, the admission error says so. Sub-agent admission uses the same rule.

## DR-52. Debate checkpoint and one reassignment

The daemon that is running a debate writes `debate_checkpoint`: the round, the candidate diff, the open issues, the delta, the attempt, the holder, and a 12-second lease. A node posts that row to the hub. While a reply is in flight the holder extends the lease. A checkpoint already marked `consensus` or `degraded` is left as it is.

When a speaker's call fails, the daemon looks for another selected model with the same role whose host is fresh, not stalled, and under its cap. That model is asked once. The project slice is built again for the new model, so a local model stays inside 12,000 characters and a cloud model receives 64,000. The status line names the model, the budget, and the attempt.

A second failure, or no living spare, stops that step. The rolling delta gains `[WORKER_UNAVAILABLE: role=coder]` (or whichever role the step was). The checkpoint becomes `degraded`.

Before that marker, the hub waits up to `models.seat_wait_timeout_secs` (default `45`), polling every `3` seconds, only while a peer hosting a selected model for that seat is fresh and at `models.max_inflight`, or transiently stale between `12` and `30` seconds. An unselected model that only advertises the same role is not used. A suspended host, or one stale beyond `30` seconds, does not keep the wait alive. The one same-role reassignment still runs after a mid-step failure, with no second wait.

A lease that expires with the debate still `open` is closed the same way. The thread gains one line that the debate stopped at that round and that the last saved reply remains. The recovery line uses a fixed attempt id, so the hub and the holder do not each append a copy. A restart delivers an `inference_done` reply and does not start a new model call.
