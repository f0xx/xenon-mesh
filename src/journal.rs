//! Local outbox and debate checkpoint.
//!
//! A finished model reply is written here before it is sent to the hub. A
//! restart sends that row again under the same attempt id. A newer attempt
//! for the same round makes the older row stale, so a late reply is not
//! appended twice and a superseded one is not appended at all.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sqlx::Row;

use crate::storage::{DbKind, Storage};

pub const FRESH_MS: i64 = 12_000;
pub const STALL_MS: i64 = 30_000;
pub const HEARTBEAT_SECS: u64 = 4;
pub const POISON_ATTEMPTS: u32 = 2;

pub fn attempt_id(
    node: &str,
    channel: &str,
    thread: &str,
    model: &str,
    round_no: u32,
    attempt_no: u32,
) -> String {
    blake3::hash(
        format!("{node}\n{channel}\n{thread}\n{model}\n{round_no}\n{attempt_no}").as_bytes(),
    )
    .to_hex()
    .to_string()
}

pub fn scope_key(channel: &str, thread: &str, round_no: u32, role: &str) -> String {
    format!("{channel}\n{thread}\n{round_no}\n{role}")
}

pub fn is_stalled(inflight: u32, progress_ms: i64, now_ms: i64) -> bool {
    inflight > 0 && now_ms.saturating_sub(progress_ms) >= STALL_MS
}

pub fn unavailable(role: &str) -> String {
    format!("[WORKER_UNAVAILABLE: role={role}]")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Claim {
    pub attempt_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub model: String,
    pub role: String,
    pub round_no: i64,
    pub attempt_no: i64,
    pub sync_hub: bool,
    pub lease_until_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outbox {
    pub attempt_id: String,
    pub channel_id: String,
    pub thread_id: String,
    pub model: String,
    pub author: String,
    pub role: String,
    pub round_no: i64,
    pub attempt_no: i64,
    pub stage: String,
    pub body: String,
    pub sync_hub: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Accept {
    Ack { seq: i64, duplicate: bool },
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub channel_id: String,
    pub thread_id: String,
    pub round_no: i64,
    pub max_rounds: i64,
    pub question: String,
    pub candidate: String,
    pub open_issues: String,
    pub delta: String,
    pub attempt_no: i64,
    pub holder: String,
    pub lease_until_ms: i64,
    pub status: String,
    pub updated_ms: i64,
}

pub async fn ensure_schema(db: &Storage) -> Result<()> {
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS journal_outbox (
            attempt_id VARCHAR(64) PRIMARY KEY,
            channel_id VARCHAR(128) NOT NULL,
            thread_id VARCHAR(128) NOT NULL,
            model TEXT NOT NULL,
            author TEXT NOT NULL DEFAULT '',
            role TEXT NOT NULL,
            round_no BIGINT NOT NULL,
            attempt_no BIGINT NOT NULL,
            stage VARCHAR(32) NOT NULL,
            body TEXT NOT NULL DEFAULT '',
            sync_hub INTEGER NOT NULL DEFAULT 0,
            lease_until_ms BIGINT NOT NULL,
            updated_ms BIGINT NOT NULL
        )",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS journal_accepts (
            scope VARCHAR(320) PRIMARY KEY,
            attempt_id VARCHAR(64) NOT NULL,
            attempt_no BIGINT NOT NULL,
            seq BIGINT NOT NULL
        )",
    )
    .execute(&db.pool)
    .await?;
    sqlx::query(
        "CREATE TABLE IF NOT EXISTS debate_checkpoint (
            channel_id VARCHAR(128) NOT NULL,
            thread_id VARCHAR(128) NOT NULL,
            round_no BIGINT NOT NULL,
            max_rounds BIGINT NOT NULL,
            question TEXT NOT NULL,
            candidate TEXT NOT NULL,
            open_issues TEXT NOT NULL,
            delta TEXT NOT NULL,
            attempt_no BIGINT NOT NULL,
            holder VARCHAR(128) NOT NULL,
            lease_until_ms BIGINT NOT NULL,
            status VARCHAR(32) NOT NULL,
            updated_ms BIGINT NOT NULL,
            PRIMARY KEY (channel_id, thread_id)
        )",
    )
    .execute(&db.pool)
    .await?;
    Ok(())
}

pub async fn claim(db: &Storage, claim: &Claim, now_ms: i64) -> Result<()> {
    let sql = match db.kind {
        DbKind::Mysql => db.q(
            "INSERT IGNORE INTO journal_outbox
             (attempt_id, channel_id, thread_id, model, author, role, round_no, attempt_no, stage, body, sync_hub, lease_until_ms, updated_ms)
             VALUES ($1, $2, $3, $4, '', $5, $6, $7, 'claimed', '', $8, $9, $10)",
        ),
        _ => db.q(
            "INSERT INTO journal_outbox
             (attempt_id, channel_id, thread_id, model, author, role, round_no, attempt_no, stage, body, sync_hub, lease_until_ms, updated_ms)
             VALUES ($1, $2, $3, $4, '', $5, $6, $7, 'claimed', '', $8, $9, $10)
             ON CONFLICT(attempt_id) DO NOTHING",
        ),
    };
    sqlx::query(&sql)
        .bind(&claim.attempt_id)
        .bind(&claim.channel_id)
        .bind(&claim.thread_id)
        .bind(&claim.model)
        .bind(&claim.role)
        .bind(claim.round_no)
        .bind(claim.attempt_no)
        .bind(i64::from(claim.sync_hub))
        .bind(claim.lease_until_ms)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn finish(
    db: &Storage,
    attempt_id: &str,
    author: &str,
    body: &str,
    now_ms: i64,
) -> Result<()> {
    let sql = db.q("UPDATE journal_outbox
         SET stage = 'inference_done', author = $2, body = $3, updated_ms = $4
         WHERE attempt_id = $1 AND stage IN ('claimed', 'inference_done')");
    sqlx::query(&sql)
        .bind(attempt_id)
        .bind(author)
        .bind(body)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn ack(db: &Storage, attempt_id: &str, now_ms: i64) -> Result<()> {
    let sql = db.q("UPDATE journal_outbox SET stage = 'acked', updated_ms = $2
         WHERE attempt_id = $1 AND stage = 'inference_done'");
    sqlx::query(&sql)
        .bind(attempt_id)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn mark_stale(db: &Storage, attempt_id: &str, now_ms: i64) -> Result<()> {
    let sql = db.q("UPDATE journal_outbox SET stage = 'stale', updated_ms = $2
         WHERE attempt_id = $1 AND stage <> 'acked'");
    sqlx::query(&sql)
        .bind(attempt_id)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn renew_claimed(db: &Storage, now_ms: i64) -> Result<()> {
    let sql = db.q(
        "UPDATE journal_outbox SET lease_until_ms = $1, updated_ms = $2 WHERE stage = 'claimed'",
    );
    sqlx::query(&sql)
        .bind(now_ms + FRESH_MS)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn expire_claimed(db: &Storage, now_ms: i64) -> Result<()> {
    let sql = db.q("UPDATE journal_outbox SET stage = 'stale', updated_ms = $2
         WHERE stage = 'claimed' AND lease_until_ms < $1");
    sqlx::query(&sql)
        .bind(now_ms)
        .bind(now_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn pending_done(db: &Storage) -> Result<Vec<Outbox>> {
    let rows = sqlx::query(
        "SELECT attempt_id, channel_id, thread_id, model, author, role, round_no, attempt_no, stage, body, sync_hub
         FROM journal_outbox WHERE stage = 'inference_done' ORDER BY updated_ms",
    )
    .fetch_all(&db.pool)
    .await?;
    Ok(rows.into_iter().map(outbox_from_row).collect())
}

#[allow(dead_code)]
pub async fn stage_of(db: &Storage, attempt_id: &str) -> Result<Option<String>> {
    let sql = db.q("SELECT stage FROM journal_outbox WHERE attempt_id = $1");
    let row = sqlx::query(&sql)
        .bind(attempt_id)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.map(|row| row.get("stage")))
}

pub async fn find_exact(
    db: &Storage,
    channel: &str,
    thread: &str,
    author: &str,
    content: &str,
) -> Result<Option<i64>> {
    let sql = db.q("SELECT seq FROM session_messages
         WHERE channel_id = $1 AND thread_id = $2 AND author = $3 AND content = $4
         LIMIT 1");
    let row = sqlx::query(&sql)
        .bind(channel)
        .bind(thread)
        .bind(author)
        .bind(content)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.map(|row| row.get("seq")))
}

struct Held {
    attempt_id: String,
    attempt_no: i64,
    seq: i64,
}

async fn held(db: &Storage, scope: &str) -> Result<Option<Held>> {
    let sql = db.q("SELECT attempt_id, attempt_no, seq FROM journal_accepts WHERE scope = $1");
    let row = sqlx::query(&sql)
        .bind(scope)
        .fetch_optional(&db.pool)
        .await?;
    Ok(row.map(|row| Held {
        attempt_id: row.get("attempt_id"),
        attempt_no: row.get("attempt_no"),
        seq: row.get("seq"),
    }))
}

async fn upsert_accept(
    db: &Storage,
    scope: &str,
    attempt_id: &str,
    attempt_no: i64,
    seq: i64,
) -> Result<()> {
    let sql = match db.kind {
        DbKind::Mysql => db.q(
            "INSERT INTO journal_accepts (scope, attempt_id, attempt_no, seq)
             VALUES ($1, $2, $3, $4)
             ON DUPLICATE KEY UPDATE
               attempt_id = IF(attempt_no <= VALUES(attempt_no), VALUES(attempt_id), attempt_id),
               attempt_no = IF(attempt_no <= VALUES(attempt_no), VALUES(attempt_no), attempt_no),
               seq = IF(attempt_no <= VALUES(attempt_no), VALUES(seq), seq)",
        ),
        _ => db.q(
            "INSERT INTO journal_accepts (scope, attempt_id, attempt_no, seq)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT(scope) DO UPDATE SET
               attempt_id = excluded.attempt_id,
               attempt_no = excluded.attempt_no,
               seq = excluded.seq
             WHERE journal_accepts.attempt_no <= excluded.attempt_no",
        ),
    };
    sqlx::query(&sql)
        .bind(scope)
        .bind(attempt_id)
        .bind(attempt_no)
        .bind(seq)
        .execute(&db.pool)
        .await?;
    Ok(())
}

/// Record that this attempt owns the round, or refuse it when a newer attempt already does.
pub async fn judge(db: &Storage, scope: &str, attempt_id: &str, attempt_no: i64) -> Result<Accept> {
    if let Some(row) = held(db, scope).await? {
        if row.attempt_id == attempt_id && row.seq > 0 {
            return Ok(Accept::Ack {
                seq: row.seq,
                duplicate: true,
            });
        }
        if row.attempt_no > attempt_no {
            return Ok(Accept::Stale);
        }
    }
    Ok(Accept::Ack {
        seq: 0,
        duplicate: false,
    })
}

pub async fn remember(
    db: &Storage,
    scope: &str,
    attempt_id: &str,
    attempt_no: i64,
    seq: i64,
) -> Result<Accept> {
    if let Some(row) = held(db, scope).await? {
        if row.attempt_no > attempt_no {
            return Ok(Accept::Stale);
        }
        if row.attempt_id == attempt_id && row.seq > 0 {
            return Ok(Accept::Ack {
                seq: row.seq,
                duplicate: true,
            });
        }
    }
    upsert_accept(db, scope, attempt_id, attempt_no, seq).await?;
    Ok(Accept::Ack {
        seq,
        duplicate: false,
    })
}

pub async fn save_checkpoint(db: &Storage, row: &Checkpoint) -> Result<()> {
    let sql = match db.kind {
        DbKind::Mysql => db.q(
            "INSERT INTO debate_checkpoint
             (channel_id, thread_id, round_no, max_rounds, question, candidate, open_issues, delta, attempt_no, holder, lease_until_ms, status, updated_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON DUPLICATE KEY UPDATE
               round_no = IF(status = 'open', VALUES(round_no), round_no),
               max_rounds = IF(status = 'open', VALUES(max_rounds), max_rounds),
               question = IF(status = 'open', VALUES(question), question),
               candidate = IF(status = 'open', VALUES(candidate), candidate),
               open_issues = IF(status = 'open', VALUES(open_issues), open_issues),
               delta = IF(status = 'open', VALUES(delta), delta),
               attempt_no = IF(status = 'open', VALUES(attempt_no), attempt_no),
               holder = IF(status = 'open', VALUES(holder), holder),
               lease_until_ms = IF(status = 'open', VALUES(lease_until_ms), lease_until_ms),
               status = IF(status = 'open', VALUES(status), status),
               updated_ms = IF(status = 'open', VALUES(updated_ms), updated_ms)",
        ),
        _ => db.q(
            "INSERT INTO debate_checkpoint
             (channel_id, thread_id, round_no, max_rounds, question, candidate, open_issues, delta, attempt_no, holder, lease_until_ms, status, updated_ms)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)
             ON CONFLICT(channel_id, thread_id) DO UPDATE SET
               round_no = excluded.round_no,
               max_rounds = excluded.max_rounds,
               question = excluded.question,
               candidate = excluded.candidate,
               open_issues = excluded.open_issues,
               delta = excluded.delta,
               attempt_no = excluded.attempt_no,
               holder = excluded.holder,
               lease_until_ms = excluded.lease_until_ms,
               status = excluded.status,
               updated_ms = excluded.updated_ms
             WHERE debate_checkpoint.status = 'open'",
        ),
    };
    sqlx::query(&sql)
        .bind(&row.channel_id)
        .bind(&row.thread_id)
        .bind(row.round_no)
        .bind(row.max_rounds)
        .bind(&row.question)
        .bind(&row.candidate)
        .bind(&row.open_issues)
        .bind(&row.delta)
        .bind(row.attempt_no)
        .bind(&row.holder)
        .bind(row.lease_until_ms)
        .bind(&row.status)
        .bind(row.updated_ms)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn renew_open(db: &Storage, holder: &str, now_ms: i64) -> Result<()> {
    let sql = db.q(
        "UPDATE debate_checkpoint SET lease_until_ms = $1, updated_ms = $2
         WHERE holder = $3 AND status = 'open'",
    );
    sqlx::query(&sql)
        .bind(now_ms + FRESH_MS)
        .bind(now_ms)
        .bind(holder)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn expired_open(db: &Storage, now_ms: i64) -> Result<Vec<Checkpoint>> {
    let sql = db.q(
        "SELECT channel_id, thread_id, round_no, max_rounds, question, candidate, open_issues, delta,
                attempt_no, holder, lease_until_ms, status, updated_ms
         FROM debate_checkpoint WHERE status = 'open' AND lease_until_ms < $1",
    );
    let rows = sqlx::query(&sql).bind(now_ms).fetch_all(&db.pool).await?;
    Ok(rows
        .into_iter()
        .map(|row| Checkpoint {
            channel_id: row.get("channel_id"),
            thread_id: row.get("thread_id"),
            round_no: row.get("round_no"),
            max_rounds: row.get("max_rounds"),
            question: row.get("question"),
            candidate: row.get("candidate"),
            open_issues: row.get("open_issues"),
            delta: row.get("delta"),
            attempt_no: row.get("attempt_no"),
            holder: row.get("holder"),
            lease_until_ms: row.get("lease_until_ms"),
            status: row.get("status"),
            updated_ms: row.get("updated_ms"),
        })
        .collect())
}

pub async fn held_open(db: &Storage, holder: &str) -> Result<Vec<Checkpoint>> {
    let sql = db.q(
        "SELECT channel_id, thread_id, round_no, max_rounds, question, candidate, open_issues, delta,
                attempt_no, holder, lease_until_ms, status, updated_ms
         FROM debate_checkpoint WHERE holder = $1 AND status = 'open'",
    );
    let rows = sqlx::query(&sql).bind(holder).fetch_all(&db.pool).await?;
    Ok(rows
        .into_iter()
        .map(|row| Checkpoint {
            channel_id: row.get("channel_id"),
            thread_id: row.get("thread_id"),
            round_no: row.get("round_no"),
            max_rounds: row.get("max_rounds"),
            question: row.get("question"),
            candidate: row.get("candidate"),
            open_issues: row.get("open_issues"),
            delta: row.get("delta"),
            attempt_no: row.get("attempt_no"),
            holder: row.get("holder"),
            lease_until_ms: row.get("lease_until_ms"),
            status: row.get("status"),
            updated_ms: row.get("updated_ms"),
        })
        .collect())
}

fn outbox_from_row(row: sqlx::any::AnyRow) -> Outbox {
    let sync: i64 = row.get("sync_hub");
    Outbox {
        attempt_id: row.get("attempt_id"),
        channel_id: row.get("channel_id"),
        thread_id: row.get("thread_id"),
        model: row.get("model"),
        author: row.get("author"),
        role: row.get("role"),
        round_no: row.get("round_no"),
        attempt_no: row.get("attempt_no"),
        stage: row.get("stage"),
        body: row.get("body"),
        sync_hub: sync != 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> Storage {
        let path = std::env::temp_dir().join(format!(
            "xmesh-journal-{}-{}",
            std::process::id(),
            crate::storage::now_ms()
        ));
        let _ = std::fs::remove_file(&path);
        Storage::connect(None, path.to_str().unwrap())
            .await
            .unwrap()
    }

    fn sample(id: &str) -> Claim {
        Claim {
            attempt_id: id.into(),
            channel_id: "lab".into(),
            thread_id: "main".into(),
            model: "huge/mesh-coder-7b".into(),
            role: "coder".into(),
            round_no: 2,
            attempt_no: 1,
            sync_hub: true,
            lease_until_ms: 1_000,
        }
    }

    #[test]
    fn an_attempt_id_is_stable_and_a_stall_needs_silence() {
        let id = attempt_id("euphoria", "lab", "main", "huge/mesh-coder-7b", 2, 1);
        assert_eq!(
            id,
            attempt_id("euphoria", "lab", "main", "huge/mesh-coder-7b", 2, 1)
        );
        assert_ne!(
            id,
            attempt_id("euphoria", "lab", "main", "huge/mesh-coder-7b", 2, 2)
        );
        assert!(!is_stalled(0, 0, STALL_MS + 1));
        assert!(!is_stalled(1, 1_000, 1_000 + STALL_MS - 1));
        assert!(is_stalled(1, 1_000, 1_000 + STALL_MS));
    }

    #[tokio::test]
    async fn a_finished_reply_is_replayed_until_it_is_acked() {
        let db = db().await;
        ensure_schema(&db).await.unwrap();
        let claim_row = sample("a1");
        claim(&db, &claim_row, 100).await.unwrap();
        finish(&db, "a1", "huge/mesh-coder-7b", "diff", 200)
            .await
            .unwrap();
        let pending = pending_done(&db).await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].body, "diff");
        assert!(pending[0].sync_hub);
        ack(&db, "a1", 300).await.unwrap();
        assert!(pending_done(&db).await.unwrap().is_empty());
        assert_eq!(stage_of(&db, "a1").await.unwrap().as_deref(), Some("acked"));
    }

    #[tokio::test]
    async fn a_newer_attempt_makes_the_old_one_stale() {
        let db = db().await;
        ensure_schema(&db).await.unwrap();
        let scope = scope_key("lab", "main", 2, "coder");
        let first = remember(&db, &scope, "a1", 1, 4).await.unwrap();
        assert_eq!(
            first,
            Accept::Ack {
                seq: 4,
                duplicate: false
            }
        );
        let again = remember(&db, &scope, "a1", 1, 4).await.unwrap();
        assert_eq!(
            again,
            Accept::Ack {
                seq: 4,
                duplicate: true
            }
        );
        let late = judge(&db, &scope, "a1", 1).await.unwrap();
        assert!(matches!(
            late,
            Accept::Ack {
                duplicate: true,
                ..
            }
        ));
        let newer = remember(&db, &scope, "a2", 2, 9).await.unwrap();
        assert_eq!(
            newer,
            Accept::Ack {
                seq: 9,
                duplicate: false
            }
        );
        let stale = judge(&db, &scope, "a1", 1).await.unwrap();
        assert_eq!(stale, Accept::Stale);
    }

    #[tokio::test]
    async fn an_expired_claim_is_dropped_and_a_closed_debate_stays_closed() {
        let db = db().await;
        ensure_schema(&db).await.unwrap();
        claim(&db, &sample("c1"), 100).await.unwrap();
        expire_claimed(&db, 5_000).await.unwrap();
        assert_eq!(stage_of(&db, "c1").await.unwrap().as_deref(), Some("stale"));
        let open = Checkpoint {
            channel_id: "lab".into(),
            thread_id: "main".into(),
            round_no: 1,
            max_rounds: 3,
            question: "fix the parser".into(),
            candidate: "diff".into(),
            open_issues: "header".into(),
            delta: String::new(),
            attempt_no: 1,
            holder: "euphoria".into(),
            lease_until_ms: 500,
            status: "open".into(),
            updated_ms: 100,
        };
        save_checkpoint(&db, &open).await.unwrap();
        let mut closed = open.clone();
        closed.status = "consensus".into();
        closed.candidate = "final".into();
        closed.lease_until_ms = 9_000;
        save_checkpoint(&db, &closed).await.unwrap();
        let mut reopened = open.clone();
        reopened.status = "open".into();
        reopened.candidate = "should-not-stick".into();
        reopened.lease_until_ms = 50;
        save_checkpoint(&db, &reopened).await.unwrap();
        let expired = expired_open(&db, 1_000).await.unwrap();
        assert!(expired.is_empty());
    }
}
