//! Optional Git-backed knowledge cards. DR-87.

use crate::config::{AppConfig, KnowledgeSection};
use crate::retrieve::lexical_score;
use crate::storage::Storage;
use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug)]
pub struct Card {
    pub card_id: String,
    pub rel_path: String,
    pub title: String,
    pub tags: Vec<String>,
    pub related: Vec<String>,
    pub is_avoid: bool,
    pub content_sha256: String,
    pub body_markdown: String,
}

#[derive(Clone, Debug)]
pub struct RankedCard {
    pub card: Card,
    pub score: f32,
}

pub fn active(cfg: &AppConfig) -> bool {
    cfg.knowledge.active()
}

/// Resolve `scope=shared|local`. An omitted scope is `shared` on the coordinator.
/// A worker defaults to `shared` only when `channel_id` is present and public or shared.
pub fn default_scope(
    is_coordinator: bool,
    requested: &str,
    channel_id: &str,
    visibility: &str,
) -> String {
    let requested = requested.trim();
    if requested == "shared" || requested == "local" {
        return requested.to_string();
    }
    if is_coordinator {
        return "shared".into();
    }
    if !channel_id.trim().is_empty() {
        let vis = crate::storage::normalize_visibility(visibility).unwrap_or("private");
        if vis == "public" || vis == "shared" {
            return "shared".into();
        }
    }
    "local".into()
}

pub fn now_utc() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    hex::encode(digest)
}

pub fn normalize_avoid(text: &str, force: bool) -> String {
    let trimmed = text.trim_start();
    if trimmed.starts_with("[AVOID]") {
        return trimmed.to_string();
    }
    if force {
        format!("[AVOID] {trimmed}")
    } else {
        text.to_string()
    }
}

pub fn card_id(rel_path: &str, id: Option<&str>, title: &str) -> String {
    if let Some(id) = id.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = format!("{rel_path}#{id}");
        if candidate.len() <= 256 {
            return candidate;
        }
        return sha256_hex(&candidate);
    }
    let normalized = title.trim().to_ascii_lowercase();
    sha256_hex(&format!("{rel_path}:{normalized}"))
}

pub fn confined_path(repo_dir: &Path, rel_path: &str) -> Result<PathBuf> {
    let rel = rel_path.trim();
    if rel.is_empty() {
        bail!("rel_path is empty");
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        bail!("rel_path must stay inside repo_dir");
    }
    for component in rel_path.components() {
        if matches!(component, Component::ParentDir | Component::Prefix(_)) {
            bail!("rel_path must stay inside repo_dir");
        }
    }
    let root = repo_dir
        .canonicalize()
        .with_context(|| format!("knowledge repo_dir {}", repo_dir.display()))?;
    let dest = root.join(rel_path);
    if let Ok(canon) = dest.canonicalize() {
        if !canon.starts_with(&root) {
            bail!("rel_path must stay inside repo_dir");
        }
        return Ok(canon);
    }
    if let Some(parent) = dest.parent() {
        if parent.exists() {
            let parent_canon = parent
                .canonicalize()
                .with_context(|| format!("knowledge path {}", parent.display()))?;
            if !parent_canon.starts_with(&root) {
                bail!("rel_path must stay inside repo_dir");
            }
        }
    }
    Ok(dest)
}

pub fn parse_file(rel_path: &str, text: &str) -> Vec<Card> {
    let mut cards = Vec::new();
    let chunks: Vec<&str> = text.split("\n<!-- card -->\n").collect();
    for chunk in chunks {
        if let Some(card) = parse_card(rel_path, chunk) {
            cards.push(card);
        }
    }
    cards
}

fn parse_card(rel_path: &str, chunk: &str) -> Option<Card> {
    let raw = chunk.trim();
    if raw.is_empty() {
        return None;
    }
    let (front, body) = split_frontmatter(raw);
    let title = front
        .get("title")
        .cloned()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| first_title(body));
    if title.trim().is_empty() && body.trim().is_empty() {
        return None;
    }
    let mut tags = split_list(front.get("tags").map(String::as_str).unwrap_or(""));
    tags.extend(split_list(
        front.get("keywords").map(String::as_str).unwrap_or(""),
    ));
    tags.extend(hashtags(body));
    tags = normalize_tags(tags);
    let related = normalize_tags(split_list(
        front.get("related").map(String::as_str).unwrap_or(""),
    ));
    let avoid_flag = front
        .get("avoid")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
        .unwrap_or(false)
        || tags.iter().any(|t| t == "avoid")
        || body.trim_start().starts_with("[AVOID]");
    let stored = normalize_avoid(body, avoid_flag);
    let id = front.get("id").map(String::as_str);
    let card_id = card_id(rel_path, id, &title);
    Some(Card {
        card_id,
        rel_path: rel_path.to_string(),
        title,
        tags,
        related,
        is_avoid: avoid_flag,
        content_sha256: sha256_hex(&stored),
        body_markdown: stored,
    })
}

fn split_frontmatter(raw: &str) -> (HashMap<String, String>, &str) {
    let mut map = HashMap::new();
    let trimmed = raw.trim_start();
    if !trimmed.starts_with("---") {
        return (map, raw);
    }
    let after = crate::text::from(trimmed, 3).trim_start_matches('\n');
    let Some(end) = after.find("\n---") else {
        return (map, raw);
    };
    let yaml = crate::text::until(after, end);
    let rest = crate::text::from(after, end + 4).trim_start_matches('\n');
    for line in yaml.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        map.insert(
            key.trim().to_ascii_lowercase(),
            value
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .to_string(),
        );
    }
    (map, rest)
}

fn first_title(body: &str) -> String {
    for line in body.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return line.trim_start_matches('#').trim().to_string();
    }
    String::new()
}

fn split_list(text: &str) -> Vec<String> {
    let text = text.trim().trim_start_matches('[').trim_end_matches(']');
    text.split([',', ' '])
        .map(|part| part.trim().trim_start_matches('#').to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn hashtags(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for token in body.split_whitespace() {
        if let Some(tag) = token.strip_prefix('#') {
            let tag =
                tag.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
            if !tag.is_empty() {
                out.push(tag.to_string());
            }
        }
    }
    out
}

fn normalize_tags(tags: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tag in tags {
        let tag = tag.trim().trim_start_matches('#').to_ascii_lowercase();
        if tag.is_empty() || !seen.insert(tag.clone()) {
            continue;
        }
        out.push(tag);
    }
    out
}

pub fn rank_cards(query: &str, cards: &[Card], tag: Option<&str>) -> Vec<RankedCard> {
    let tag = tag
        .map(|t| t.trim().trim_start_matches('#').to_ascii_lowercase())
        .filter(|t| !t.is_empty());
    let query_tokens: HashSet<String> = query
        .split_whitespace()
        .map(|t| t.trim_start_matches('#').to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut ranked = Vec::new();
    for card in cards {
        if let Some(tag) = tag.as_deref() {
            if !card.tags.iter().any(|have| have == tag) {
                continue;
            }
        }
        let lexical =
            lexical_score(query, &card.body_markdown).max(lexical_score(query, &card.rel_path));
        if lexical <= 0.0 {
            continue;
        }
        let mut bonus = 0.0f32;
        for item in &card.tags {
            if query_tokens.contains(item) {
                bonus += 0.15;
            }
        }
        for item in &card.related {
            if query_tokens.contains(item) {
                bonus += 0.05;
            }
        }
        if bonus > 0.45 {
            bonus = 0.45;
        }
        ranked.push(RankedCard {
            card: card.clone(),
            score: lexical + bonus,
        });
    }
    ranked.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    ranked
}

pub fn inject_block(
    ranked: &[RankedCard],
    max_cards: usize,
    max_chars: usize,
) -> (String, Vec<String>) {
    let mut out = String::new();
    let mut ids = Vec::new();
    for item in ranked.iter().take(max_cards) {
        let heading = if item.card.body_markdown.trim_start().starts_with("[AVOID]") {
            "KNOWLEDGE ANTI-PATTERN"
        } else {
            "KNOWLEDGE"
        };
        let piece = format!(
            "### [{heading}] {}\n{}\n",
            item.card.title, item.card.body_markdown
        );
        if out.len().saturating_add(piece.len()) > max_chars && !out.is_empty() {
            break;
        }
        out.push_str(&piece);
        ids.push(item.card.card_id.clone());
        if out.len() >= max_chars {
            break;
        }
    }
    (out, ids)
}

pub fn scan_cards(repo_dir: &Path) -> Result<Vec<Card>> {
    let mut cards = Vec::new();
    scan_dir(repo_dir, repo_dir, &mut cards)?;
    Ok(cards)
}

fn scan_dir(root: &Path, dir: &Path, cards: &mut Vec<Card>) -> Result<()> {
    let entries = std::fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            scan_dir(root, &path, cards)?;
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let rel = match path.strip_prefix(root) {
            Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
            Err(_) => path.to_string_lossy().replace('\\', "/"),
        };
        let text =
            std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        cards.extend(parse_file(&rel, &text));
    }
    Ok(())
}

pub async fn reindex(db: &Storage, cfg: &AppConfig) -> Result<usize> {
    if !active(cfg) {
        return Ok(0);
    }
    let root = PathBuf::from(cfg.knowledge.repo_dir.trim());
    if !root.is_dir() {
        bail!("knowledge.repo_dir is not a directory");
    }
    let cards = scan_cards(&root)?;
    let now = now_utc();
    let mut keep = HashSet::new();
    for card in &cards {
        if let Some(stats) = db.knowledge_stats(&card.card_id).await? {
            if stats.tombstoned != 0 {
                if stats.content_sha256 == card.content_sha256 {
                    continue;
                }
                db.delete_knowledge_stats(&card.card_id).await?;
            } else if stats.content_sha256 != card.content_sha256 {
                db.refresh_knowledge_hash(&card.card_id, &card.content_sha256, now)
                    .await?;
            }
        }
        db.upsert_knowledge_card(card, now).await?;
        keep.insert(card.card_id.clone());
    }
    db.drop_missing_knowledge_cards(&keep).await?;
    Ok(keep.len())
}

pub fn git_available(repo_dir: &Path) -> bool {
    repo_dir.join(".git").exists()
}

fn git_output(repo: &Path, args: &[&str]) -> Result<std::process::Output> {
    crate::git_cmd::at(repo)
        .args(args)
        .output()
        .with_context(|| format!("git {}", args.join(" ")))
}

fn git_ok(repo: &Path, args: &[&str]) -> Result<String> {
    let output = git_output(repo, args)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() || stderr.to_ascii_lowercase().contains("error:") {
        bail!("git {} failed: {}", args.join(" "), stderr.trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

pub fn porcelain_dirty(repo: &Path) -> Result<bool> {
    let text = git_ok(repo, &["status", "--porcelain"])?;
    Ok(!text.trim().is_empty())
}

pub fn has_commits(repo: &Path) -> bool {
    git_output(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])
        .map(|output| output.status.success())
        .unwrap_or(false)
}

pub fn current_branch(repo: &Path) -> Result<String> {
    if let Ok(name) = git_ok(repo, &["symbolic-ref", "--short", "HEAD"]) {
        if !name.is_empty() && name != "HEAD" {
            return Ok(name);
        }
    }
    git_ok(repo, &["rev-parse", "--abbrev-ref", "HEAD"])
}

fn remote_has_branch(repo: &Path, remote: &str, branch: &str) -> Result<bool> {
    let listed = git_ok(repo, &["ls-remote", "--heads", remote, branch])?;
    Ok(!listed.trim().is_empty())
}

pub fn sync_repo(cfg: &KnowledgeSection) -> Result<()> {
    let root = PathBuf::from(cfg.repo_dir.trim());
    if !git_available(&root) {
        return Ok(());
    }
    let mode = cfg.effective_sync_mode();
    if mode == "manual" {
        return Ok(());
    }
    if porcelain_dirty(&root)? {
        tracing::warn!("knowledge sync skipped: working tree is dirty");
        return Ok(());
    }
    let branch = current_branch(&root)?;
    let remote = cfg.remote_name.trim();
    if !remote_has_branch(&root, remote, &branch)? {
        return Ok(());
    }
    if mode == "pull_only" {
        if let Err(err) = git_ok(&root, &["pull", "--ff-only", remote, &branch]) {
            tracing::warn!("knowledge pull --ff-only failed: {err}");
        }
        return Ok(());
    }
    if mode == "pull_rebase_push" {
        if let Err(err) = git_ok(&root, &["pull", "--rebase", remote, &branch]) {
            let _ = git_output(&root, &["rebase", "--abort"]);
            tracing::warn!("knowledge pull --rebase failed: {err}");
            return Ok(());
        }
        let range = format!("{remote}/{branch}..HEAD");
        match git_ok(&root, &["rev-list", "--count", &range]) {
            Ok(count) if count.parse::<u64>().unwrap_or(0) > 0 => {
                if let Err(err) = git_ok(&root, &["push", remote, &branch]) {
                    tracing::warn!("knowledge push failed: {err}");
                }
            }
            Ok(_) => {}
            Err(err) => tracing::warn!("knowledge rev-list failed: {err}"),
        }
    }
    Ok(())
}

pub fn commit_card(repo: &Path, rel_path: &str) -> Result<()> {
    git_ok(repo, &["add", "--", rel_path])?;
    git_ok(
        repo,
        &[
            "-c",
            "user.name=xmeshd",
            "-c",
            "user.email=xmeshd@localhost",
            "commit",
            "-m",
            "knowledge: approve card",
        ],
    )?;
    Ok(())
}

pub fn append_card(repo: &Path, rel_path: &str, card_text: &str) -> Result<()> {
    let dest = confined_path(repo, rel_path)?;
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut body = if dest.exists() {
        std::fs::read_to_string(&dest)?
    } else {
        String::new()
    };
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    if !body.is_empty() {
        body.push_str("\n<!-- card -->\n");
    }
    body.push_str(card_text.trim());
    body.push('\n');
    std::fs::write(&dest, body)?;
    Ok(())
}

pub fn render_proposal_card(title: &str, tags: &[String], avoid: bool, body: &str) -> String {
    let mut tags = tags.to_vec();
    if avoid && !tags.iter().any(|t| t.eq_ignore_ascii_case("avoid")) {
        tags.push("avoid".into());
    }
    let body = normalize_avoid(body, avoid);
    format!(
        "---\ntitle: {title}\ntags: [{}]\navoid: {avoid}\n---\n{body}\n",
        tags.join(", ")
    )
}

pub async fn vote_card(db: &Storage, card_id: &str, vote: i32) -> Result<()> {
    if vote != 1 && vote != -1 {
        bail!("vote must be 1 or -1");
    }
    let existing = db.knowledge_stats(card_id).await?;
    let next = crate::adapt::next_score(existing.as_ref().map(|row| row.score), vote);
    let hash = if let Some(card) = db.knowledge_card(card_id).await? {
        card.content_sha256
    } else if let Some(row) = existing.as_ref() {
        row.content_sha256.clone()
    } else {
        bail!("unknown card");
    };
    let now = now_utc();
    if !crate::adapt::score_survives(next) {
        db.tombstone_knowledge(card_id, &hash, now).await?;
        db.delete_knowledge_card(card_id).await?;
        return Ok(());
    }
    db.put_knowledge_score(card_id, next, &hash, now).await?;
    Ok(())
}

pub async fn prompt_block(
    db: &Storage,
    cfg: &AppConfig,
    channel: &str,
    query: &str,
) -> Result<String> {
    if !active(cfg) || crate::quarantine::skips_repo_context(channel) {
        return Ok(String::new());
    }
    let cards = db.list_knowledge_cards().await?;
    let ranked = rank_cards(query, &cards, None);
    let (block, ids) = inject_block(
        &ranked,
        cfg.knowledge.max_injected_cards as usize,
        cfg.knowledge.max_injected_chars as usize,
    );
    db.bump_knowledge_hits(&ids).await?;
    Ok(block)
}

pub async fn search_text(
    db: &Storage,
    cfg: &AppConfig,
    query: &str,
    tag: Option<&str>,
    limit: usize,
) -> Result<String> {
    if !active(cfg) {
        bail!("knowledge is inactive");
    }
    let cards = db.list_knowledge_cards().await?;
    let ranked = rank_cards(query, &cards, tag);
    let mut out = String::new();
    for item in ranked.into_iter().take(limit.max(1)) {
        out.push_str(&format!(
            "{} ({})\n{}\n\n",
            item.card.title, item.card.card_id, item.card.body_markdown
        ));
    }
    if out.is_empty() {
        Ok("no knowledge cards matched".into())
    } else {
        Ok(out)
    }
}

pub async fn knowledge_loop(db: std::sync::Arc<Storage>, cfg: std::sync::Arc<AppConfig>) {
    if !active(&cfg) {
        return;
    }
    let root = PathBuf::from(cfg.knowledge.repo_dir.trim());
    if !git_available(&root) && cfg.knowledge.effective_sync_mode() != "manual" {
        tracing::info!("knowledge.repo_dir has no .git; sync stays idle and indexing continues");
    } else if git_available(&root)
        && cfg.knowledge.effective_sync_mode() != "manual"
        && !has_commits(&root)
    {
        tracing::info!(
            "knowledge.repo_dir has no commits yet; sync waits for the first remote branch"
        );
    }
    if let Err(err) = reindex(&db, &cfg).await {
        tracing::warn!("knowledge reindex failed: {err}");
    }
    let interval = cfg.knowledge.sync_interval_secs;
    if interval == 0 || cfg.knowledge.effective_sync_mode() == "manual" {
        return;
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(interval as u64)).await;
        if git_available(&root) {
            if let Err(err) = sync_repo(&cfg.knowledge) {
                tracing::warn!("knowledge sync failed: {err}");
            }
        }
        if let Err(err) = reindex(&db, &cfg).await {
            tracing::warn!("knowledge reindex failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cards_split_on_html_marker_and_keep_setext_headings() {
        let text = "Title\n===\nbody one\n<!-- card -->\n# Two\nbody two\n";
        let cards = parse_file("notes.md", text);
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].title, "Title");
        assert_eq!(cards[1].title, "Two");
    }

    #[test]
    fn avoid_prefix_is_idempotent_after_trim() {
        let once = normalize_avoid("  [AVOID] keep lease", true);
        assert_eq!(once, "[AVOID] keep lease");
        let twice = normalize_avoid(&once, true);
        assert_eq!(twice, "[AVOID] keep lease");
    }

    #[test]
    fn long_frontmatter_id_hashes_to_64() {
        let id = "x".repeat(300);
        let card_id = card_id("very/long/path.md", Some(&id), "Title");
        assert_eq!(card_id.len(), 64);
    }

    #[test]
    fn tag_boost_requires_lexical_overlap() {
        let card = Card {
            card_id: "a".into(),
            rel_path: "a.md".into(),
            title: "alpha".into(),
            tags: vec!["zephyr".into()],
            related: vec![],
            is_avoid: false,
            content_sha256: "h".into(),
            body_markdown: "unrelated body".into(),
        };
        assert!(rank_cards("zephyr", std::slice::from_ref(&card), None).is_empty());
        let hit = Card {
            body_markdown: "zephyr lease window".into(),
            ..card
        };
        let ranked = rank_cards("zephyr", &[hit], None);
        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].score > 0.0);
    }

    #[test]
    fn omitted_scope_follows_coordinator_and_channel_visibility() {
        assert_eq!(default_scope(true, "", "", "private"), "shared");
        assert_eq!(default_scope(false, "", "", "public"), "local");
        assert_eq!(default_scope(false, "", "general", "public"), "shared");
        assert_eq!(default_scope(false, "", "lab", "shared"), "shared");
        assert_eq!(default_scope(false, "", "secret", "private"), "local");
        assert_eq!(default_scope(false, "local", "general", "public"), "local");
        assert_eq!(default_scope(true, "local", "general", "public"), "local");
        assert_eq!(default_scope(false, "", "other", "private"), "local");
    }

    #[test]
    fn related_boost_requires_lexical_overlap() {
        let card = Card {
            card_id: "a".into(),
            rel_path: "a.md".into(),
            title: "alpha".into(),
            tags: vec![],
            related: vec!["lease".into()],
            is_avoid: false,
            content_sha256: "h".into(),
            body_markdown: "unrelated body".into(),
        };
        assert!(rank_cards("lease", std::slice::from_ref(&card), None).is_empty());
        let hit = Card {
            body_markdown: "lease window stays open".into(),
            ..card
        };
        let ranked = rank_cards("lease", &[hit], None);
        assert_eq!(ranked.len(), 1);
        assert!(ranked[0].score > 0.0);
    }

    #[test]
    fn parent_dir_is_rejected() {
        let dir = std::env::temp_dir().join(format!("xmesh-know-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        assert!(confined_path(&dir, "../escape.md").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tombstone_skips_unchanged_hash_and_resets_after_edit() {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-know-db-{}-{}",
            std::process::id(),
            now_utc()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("k.db");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("card.md"), "# Lease\nkeep the lease at 12s\n").unwrap();
        let db = Storage::connect(None, db_path.to_str().unwrap())
            .await
            .unwrap();
        let cfg = crate::config::AppConfig {
            schema: crate::config::SchemaVersion(1),
            node: serde_json::from_value(serde_json::json!({
                "id": "node-a",
                "mode": "node",
                "listen_addr": "127.0.0.1:8443",
                "hmac_secret_path": "/tmp/hmac.key"
            }))
            .unwrap(),
            storage: serde_json::from_value(serde_json::json!({
                "primary_url": null,
                "fallback_sqlite": db_path.to_str().unwrap()
            }))
            .unwrap(),
            git: serde_json::from_value(serde_json::json!({"bare_repos_root": null})).unwrap(),
            gemini: Default::default(),
            models: Default::default(),
            deploy_pipelines: Default::default(),
            calendar: Default::default(),
            browse: Default::default(),
            adapt: Default::default(),
            mcp: Default::default(),
            idle_jobs: Default::default(),
            pricing: Default::default(),
            knowledge: crate::config::KnowledgeSection {
                repo_dir: repo.to_string_lossy().into_owned(),
                enabled: Some(true),
                ..Default::default()
            },
        };
        reindex(&db, &cfg).await.unwrap();
        let cards = db.list_knowledge_cards().await.unwrap();
        assert_eq!(cards.len(), 1);
        let id = cards[0].card_id.clone();
        vote_card(&db, &id, 1).await.unwrap();
        let first = db.knowledge_stats(&id).await.unwrap().unwrap();
        assert_eq!(first.card_id, id);
        assert_eq!(first.score, 1);
        assert_eq!(first.hits, 0);
        assert_eq!(first.tombstoned, 0);
        db.bump_knowledge_hits(std::slice::from_ref(&id))
            .await
            .unwrap();
        assert_eq!(db.knowledge_stats(&id).await.unwrap().unwrap().hits, 1);
        vote_card(&db, &id, -1).await.unwrap();
        vote_card(&db, &id, -1).await.unwrap();
        vote_card(&db, &id, -1).await.unwrap();
        assert!(db.knowledge_card(&id).await.unwrap().is_none());
        let buried = db.knowledge_stats(&id).await.unwrap().unwrap();
        assert_eq!(buried.tombstoned, 1);
        assert!(buried.updated_at_utc > 0);
        reindex(&db, &cfg).await.unwrap();
        assert!(db.knowledge_card(&id).await.unwrap().is_none());
        std::fs::write(repo.join("card.md"), "# Lease\nkeep the lease at 15s\n").unwrap();
        reindex(&db, &cfg).await.unwrap();
        assert!(db.knowledge_card(&id).await.unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn unvoted_inject_does_not_create_stats_and_free_skips_cards() {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-know-hits-{}-{}",
            std::process::id(),
            now_utc()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("k.db");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("card.md"), "# Lease\nkeep the lease at 12s\n").unwrap();
        let db = Storage::connect(None, db_path.to_str().unwrap())
            .await
            .unwrap();
        let cfg = crate::config::AppConfig {
            schema: crate::config::SchemaVersion(1),
            node: serde_json::from_value(serde_json::json!({
                "id": "node-a",
                "mode": "node",
                "listen_addr": "127.0.0.1:8443",
                "hmac_secret_path": "/tmp/hmac.key"
            }))
            .unwrap(),
            storage: serde_json::from_value(serde_json::json!({
                "primary_url": null,
                "fallback_sqlite": db_path.to_str().unwrap()
            }))
            .unwrap(),
            git: serde_json::from_value(serde_json::json!({"bare_repos_root": null})).unwrap(),
            gemini: Default::default(),
            models: Default::default(),
            deploy_pipelines: Default::default(),
            calendar: Default::default(),
            browse: Default::default(),
            adapt: Default::default(),
            mcp: Default::default(),
            idle_jobs: Default::default(),
            pricing: Default::default(),
            knowledge: crate::config::KnowledgeSection {
                repo_dir: repo.to_string_lossy().into_owned(),
                enabled: Some(true),
                ..Default::default()
            },
        };
        reindex(&db, &cfg).await.unwrap();
        let cards = db.list_knowledge_cards().await.unwrap();
        assert_eq!(cards.len(), 1);
        let id = cards[0].card_id.clone();
        let block = prompt_block(&db, &cfg, "general", "lease window")
            .await
            .unwrap();
        assert!(block.contains("keep the lease"));
        assert!(db.knowledge_stats(&id).await.unwrap().is_none());
        let skipped = prompt_block(&db, &cfg, "free/lounge", "lease window")
            .await
            .unwrap();
        assert!(skipped.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn first_downvote_still_starts_at_one() {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-know-vote-{}-{}",
            std::process::id(),
            now_utc()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("k.db");
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("card.md"), "# Lease\nkeep the lease at 12s\n").unwrap();
        let db = Storage::connect(None, db_path.to_str().unwrap())
            .await
            .unwrap();
        let cfg = crate::config::AppConfig {
            schema: crate::config::SchemaVersion(1),
            node: serde_json::from_value(serde_json::json!({
                "id": "node-a",
                "mode": "node",
                "listen_addr": "127.0.0.1:8443",
                "hmac_secret_path": "/tmp/hmac.key"
            }))
            .unwrap(),
            storage: serde_json::from_value(serde_json::json!({
                "primary_url": null,
                "fallback_sqlite": db_path.to_str().unwrap()
            }))
            .unwrap(),
            git: serde_json::from_value(serde_json::json!({"bare_repos_root": null})).unwrap(),
            gemini: Default::default(),
            models: Default::default(),
            deploy_pipelines: Default::default(),
            calendar: Default::default(),
            browse: Default::default(),
            adapt: Default::default(),
            mcp: Default::default(),
            idle_jobs: Default::default(),
            pricing: Default::default(),
            knowledge: crate::config::KnowledgeSection {
                repo_dir: repo.to_string_lossy().into_owned(),
                enabled: Some(true),
                ..Default::default()
            },
        };
        reindex(&db, &cfg).await.unwrap();
        let id = db.list_knowledge_cards().await.unwrap()[0].card_id.clone();
        vote_card(&db, &id, -1).await.unwrap();
        assert_eq!(db.knowledge_stats(&id).await.unwrap().unwrap().score, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_clone_sync_waits_until_the_remote_has_a_branch() {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-know-empty-{}-{}",
            std::process::id(),
            now_utc()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bare = dir.join("bare.git");
        let clone = dir.join("clone");
        let seed = dir.join("seed");
        let init = crate::git_cmd::at(&dir)
            .args(["init", "--bare", "-q", "bare.git"])
            .output()
            .unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let cloned = crate::git_cmd::clone_from(&bare)
            .args([
                "clone",
                "-q",
                bare.to_str().unwrap(),
                clone.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        assert!(!has_commits(&clone));
        let branch = current_branch(&clone).unwrap();
        assert!(!branch.is_empty());
        let cfg = crate::config::KnowledgeSection {
            repo_dir: clone.to_string_lossy().into_owned(),
            enabled: Some(true),
            sync_mode: "pull_only".into(),
            remote_name: "origin".into(),
            ..Default::default()
        };
        sync_repo(&cfg).unwrap();
        assert!(!has_commits(&clone));

        std::fs::create_dir_all(&seed).unwrap();
        let seed_init = crate::git_cmd::at(&seed)
            .args(["init", "-q"])
            .output()
            .unwrap();
        assert!(seed_init.status.success());
        std::fs::write(seed.join("card.md"), "# Lease\nkeep the lease at 12s\n").unwrap();
        let added = crate::git_cmd::at(&seed)
            .args(["add", "--", "card.md"])
            .output()
            .unwrap();
        assert!(added.status.success());
        let committed = crate::git_cmd::at(&seed)
            .args([
                "-c",
                "user.name=xmeshd",
                "-c",
                "user.email=xmeshd@localhost",
                "commit",
                "-qm",
                "seed",
            ])
            .output()
            .unwrap();
        assert!(
            committed.status.success(),
            "{}",
            String::from_utf8_lossy(&committed.stderr)
        );
        let pushed = crate::git_cmd::at(&seed)
            .args(["push", "-q", bare.to_str().unwrap(), "HEAD"])
            .output()
            .unwrap();
        assert!(
            pushed.status.success(),
            "{}",
            String::from_utf8_lossy(&pushed.stderr)
        );
        sync_repo(&cfg).unwrap();
        assert!(has_commits(&clone));
        assert!(clone.join("card.md").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
