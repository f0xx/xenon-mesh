//! `ir_blobs` and `ir_trees`. Postgres also gets a simple-text GIN index
//! so a symbol lookup does not scan every blob.

use crate::storage::{DbKind, Storage};
use anyhow::Result;
use sqlx::Row;

pub async fn ensure_schema(db: &Storage) -> Result<()> {
    let blob = match db.kind {
        DbKind::Postgres => "BYTEA",
        DbKind::Mysql => "LONGBLOB",
        DbKind::Sqlite => "BLOB",
    };
    let blobs = format!(
        "CREATE TABLE IF NOT EXISTS ir_blobs (
            blob_oid VARCHAR(64) PRIMARY KEY,
            language VARCHAR(32) NOT NULL,
            ir_zstd {blob} NOT NULL,
            defined_symbols TEXT NOT NULL,
            referenced_symbols TEXT NOT NULL
        )"
    );
    sqlx::query(&blobs).execute(&db.pool).await?;
    let trees = format!(
        "CREATE TABLE IF NOT EXISTS ir_trees (
            tree_oid VARCHAR(64) PRIMARY KEY,
            manifest_zstd {blob} NOT NULL,
            file_count BIGINT NOT NULL
        )"
    );
    sqlx::query(&trees).execute(&db.pool).await?;
    if db.kind == DbKind::Postgres {
        let _ = sqlx::query(
            "CREATE INDEX IF NOT EXISTS ir_blobs_symbols_gin
             ON ir_blobs USING GIN (to_tsvector('simple', defined_symbols))",
        )
        .execute(&db.pool)
        .await;
    }
    Ok(())
}

pub async fn put_blob(
    db: &Storage,
    oid: &str,
    language: &str,
    ir_zstd: &[u8],
    defined: &str,
    referenced: &str,
) -> Result<()> {
    let sql = match db.kind {
        DbKind::Mysql => db.q(
            "INSERT INTO ir_blobs (blob_oid, language, ir_zstd, defined_symbols, referenced_symbols)
             VALUES ($1, $2, $3, $4, $5)
             ON DUPLICATE KEY UPDATE language = VALUES(language), ir_zstd = VALUES(ir_zstd),
             defined_symbols = VALUES(defined_symbols), referenced_symbols = VALUES(referenced_symbols)",
        ),
        _ => db.q(
            "INSERT INTO ir_blobs (blob_oid, language, ir_zstd, defined_symbols, referenced_symbols)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT(blob_oid) DO UPDATE SET language = $2, ir_zstd = $3,
             defined_symbols = $4, referenced_symbols = $5",
        ),
    };
    sqlx::query(&sql)
        .bind(oid)
        .bind(language)
        .bind(ir_zstd)
        .bind(defined)
        .bind(referenced)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn get_blob(db: &Storage, oid: &str) -> Result<Option<Vec<u8>>> {
    let sql = db.q("SELECT ir_zstd FROM ir_blobs WHERE blob_oid = $1");
    let row = sqlx::query(&sql).bind(oid).fetch_optional(&db.pool).await?;
    Ok(row.map(|row| row.get("ir_zstd")))
}

pub async fn known<'a>(db: &Storage, oids: &'a [String]) -> Result<Vec<String>> {
    let mut found = Vec::new();
    for chunk in oids.chunks(80) {
        if chunk.is_empty() {
            continue;
        }
        let mut sql = String::from("SELECT blob_oid FROM ir_blobs WHERE blob_oid IN (");
        for (idx, _) in chunk.iter().enumerate() {
            if idx > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&format!("${}", idx + 1));
        }
        sql.push(')');
        let sql = db.q(&sql);
        let mut query = sqlx::query(&sql);
        for oid in chunk {
            query = query.bind(oid);
        }
        let rows = query.fetch_all(&db.pool).await?;
        for row in rows {
            found.push(row.get("blob_oid"));
        }
    }
    Ok(found)
}

#[allow(dead_code)]
pub async fn find_defined(db: &Storage, name: &str) -> Result<Vec<Vec<u8>>> {
    let sql = db.q("SELECT ir_zstd FROM ir_blobs WHERE defined_symbols LIKE $1 LIMIT 20");
    let rows = sqlx::query(&sql)
        .bind(format!("% {name} %"))
        .fetch_all(&db.pool)
        .await?;
    Ok(rows.into_iter().map(|row| row.get("ir_zstd")).collect())
}

pub async fn put_tree(db: &Storage, oid: &str, manifest: &[u8], file_count: i64) -> Result<()> {
    let sql = match db.kind {
        DbKind::Mysql => db.q(
            "INSERT INTO ir_trees (tree_oid, manifest_zstd, file_count) VALUES ($1, $2, $3)
             ON DUPLICATE KEY UPDATE manifest_zstd = VALUES(manifest_zstd), file_count = VALUES(file_count)",
        ),
        _ => db.q(
            "INSERT INTO ir_trees (tree_oid, manifest_zstd, file_count) VALUES ($1, $2, $3)
             ON CONFLICT(tree_oid) DO UPDATE SET manifest_zstd = $2, file_count = $3",
        ),
    };
    sqlx::query(&sql)
        .bind(oid)
        .bind(manifest)
        .bind(file_count)
        .execute(&db.pool)
        .await?;
    Ok(())
}

pub async fn get_tree(db: &Storage, oid: &str) -> Result<Option<Vec<u8>>> {
    let sql = db.q("SELECT manifest_zstd FROM ir_trees WHERE tree_oid = $1");
    let row = sqlx::query(&sql).bind(oid).fetch_optional(&db.pool).await?;
    Ok(row.map(|row| row.get("manifest_zstd")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_blob_and_a_tree_round_trip_in_sqlite() {
        let path = std::env::temp_dir().join(format!("xmesh-ir-db-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Storage::connect(None, path.to_str().unwrap())
            .await
            .unwrap();
        ensure_schema(&db).await.unwrap();
        put_blob(&db, "abc", "rust", b"xyz", " parse_header ", " Header ")
            .await
            .unwrap();
        assert_eq!(get_blob(&db, "abc").await.unwrap().unwrap(), b"xyz");
        let known = known(&db, &["abc".into(), "missing".into()]).await.unwrap();
        assert_eq!(known, vec!["abc".to_string()]);
        let found = find_defined(&db, "parse_header").await.unwrap();
        assert_eq!(found.len(), 1);
        put_tree(&db, "tree", b"manifest", 3).await.unwrap();
        assert_eq!(get_tree(&db, "tree").await.unwrap().unwrap(), b"manifest");
        let _ = std::fs::remove_file(&path);
    }
}
