//! DR-83 repository rules discovery.
//!
//! Root `AGENTS.md` and `.xmeshd.rules` are read from the turn-start Git tree
//! and injected into a repository prompt. The daemon stays workflow-agnostic.

use crate::ir::allow_other_owners;
use git2::{ObjectType, Repository};
use std::path::Path;

pub const AGENTS: &str = "AGENTS.md";
pub const XMESHD_RULES: &str = ".xmeshd.rules";
pub const RULE_FILES: [&str; 2] = [AGENTS, XMESHD_RULES];

const PER_FILE_CHARS: usize = 4_000;
const BLOCK_CHARS: usize = 8_000;
const NAMED_FILE_CHARS: usize = 32_000;
const MARKER: &str = "\n…[truncated]";
const DIRECTIVE: &str = "Follow repository conventions from `AGENTS.md` and `.xmeshd.rules` below when proposing branches, commits, patches, or review verdicts.";

#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    pub block: String,
    pub loaded: Vec<String>,
    pub named: String,
}

pub fn query_names_file(path: &str, query: &str) -> bool {
    let query = query.to_ascii_lowercase();
    let path = path.to_ascii_lowercase();
    if query.contains(&path) {
        return true;
    }
    let name = path.rsplit('/').next().unwrap_or(&path);
    if name.len() >= 4 && query.contains(name) {
        return true;
    }
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    stem.len() >= 8 && query.contains(stem)
}

pub fn is_root_rule_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower == "agents.md" || lower == ".xmeshd.rules"
}

pub fn skip_unnamed_rule(path: &str, query: &str, loaded: &[String]) -> bool {
    skip_loaded_rule(path, loaded) && !query_names_file(path, query)
}

pub fn skip_loaded_rule(path: &str, loaded: &[String]) -> bool {
    is_root_rule_path(path) && loaded.iter().any(|name| name.eq_ignore_ascii_case(path))
}

pub fn load_snapshot(repo: &Path, git_ref: &str, query: &str) -> Snapshot {
    let git_ref = if git_ref.trim().is_empty() {
        "HEAD"
    } else {
        git_ref.trim()
    };
    let agents = read_root_text(repo, git_ref, AGENTS);
    let rules = read_root_text(repo, git_ref, XMESHD_RULES);
    let mut loaded = Vec::new();
    if rules.is_some() {
        loaded.push(XMESHD_RULES.to_string());
    }
    if agents.is_some() {
        loaded.push(AGENTS.to_string());
    }
    let block = format_block(rules.as_deref(), agents.as_deref());
    let named = named_attach(repo, git_ref, query);
    Snapshot {
        block,
        loaded,
        named,
    }
}

pub fn named_attach(repo: &Path, git_ref: &str, query: &str) -> String {
    let git_ref = if git_ref.trim().is_empty() {
        "HEAD"
    } else {
        git_ref.trim()
    };
    let mut blocks = Vec::new();
    for name in RULE_FILES {
        if !query_names_file(name, query) {
            continue;
        }
        let Some(text) = read_root_text(repo, git_ref, name) else {
            continue;
        };
        let body = crate::browse::format_line_slice(&text, None, NAMED_FILE_CHARS);
        if body.trim().is_empty() {
            continue;
        }
        blocks.push(format!("### [CODE: {name}]\n{body}"));
    }
    blocks.join("\n\n")
}

fn format_block(rules: Option<&str>, agents: Option<&str>) -> String {
    if rules.is_none() && agents.is_none() {
        return String::new();
    }
    let mut headers = Vec::new();
    if rules.is_some() {
        headers.push(header(XMESHD_RULES));
    }
    if agents.is_some() {
        headers.push(header(AGENTS));
    }
    let overhead = chars(DIRECTIVE) + headers.iter().map(|h| chars(h) + 2).sum::<usize>() + 2;
    let mut remain = BLOCK_CHARS.saturating_sub(overhead);
    let rules_take = rules.map(|_| PER_FILE_CHARS.min(remain)).unwrap_or(0);
    remain = remain.saturating_sub(rules_take);
    let agents_take = agents.map(|_| PER_FILE_CHARS.min(remain)).unwrap_or(0);

    let mut out = String::from(DIRECTIVE);
    if let Some(text) = rules {
        out.push_str("\n\n");
        out.push_str(&header(XMESHD_RULES));
        out.push('\n');
        out.push_str(&fit_file(
            text,
            rules_take,
            BLOCK_CHARS.saturating_sub(chars(&out)),
        ));
    }
    if let Some(text) = agents {
        out.push_str("\n\n");
        out.push_str(&header(AGENTS));
        out.push('\n');
        out.push_str(&fit_file(
            text,
            agents_take,
            BLOCK_CHARS.saturating_sub(chars(&out)),
        ));
    }
    if chars(&out) > BLOCK_CHARS {
        out = take_chars(&out, BLOCK_CHARS);
    }
    out
}

fn header(name: &str) -> String {
    format!("## Repository Rules: {name}")
}

fn fit_file(text: &str, content_cap: usize, block_room: usize) -> String {
    let cap = content_cap.min(block_room);
    if chars(text) <= cap {
        return text.to_string();
    }
    let marker_len = chars(MARKER);
    let keep = cap
        .saturating_sub(marker_len)
        .min(block_room.saturating_sub(marker_len));
    let mut out = take_chars(text, keep);
    if chars(&out) + marker_len <= block_room.max(keep + marker_len) {
        out.push_str(MARKER);
    }
    out
}

fn read_root_text(repo_path: &Path, git_ref: &str, name: &str) -> Option<String> {
    allow_other_owners();
    let repo = Repository::open(repo_path).ok()?;
    let object = repo.revparse_single(git_ref).ok()?;
    let tree = object.peel_to_tree().ok()?;
    let entry = tree.get_name(name)?;
    if entry.filemode() == 0o120000 {
        return None;
    }
    if entry.kind() != Some(ObjectType::Blob) {
        return None;
    }
    let blob = repo.find_blob(entry.id()).ok()?;
    let bytes = blob.content();
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return None;
    }
    let text = std::str::from_utf8(bytes).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    Some(text.to_string())
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

fn take_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn temp_repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-rules-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn commit_files(dir: &Path, files: &[(&str, &[u8])]) {
        let repo = git2::Repository::init(dir).unwrap();
        let mut index = repo.index().unwrap();
        for (name, body) in files {
            fs::write(dir.join(name), body).unwrap();
            index.add_path(Path::new(name)).unwrap();
        }
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("xmesh", "xmesh@localhost").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
    }

    #[test]
    fn missing_rule_files_leave_an_empty_block() {
        let dir = temp_repo("missing");
        commit_files(&dir, &[("README.md", b"hello\n")]);
        let snap = load_snapshot(&dir, "HEAD", "what is this");
        assert!(snap.block.is_empty());
        assert!(snap.loaded.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rules_are_allocated_before_agents_and_stay_inside_the_block_cap() {
        let dir = temp_repo("caps");
        let rules = "r".repeat(5_000);
        let agents = "a".repeat(5_000);
        commit_files(
            &dir,
            &[
                (XMESHD_RULES, rules.as_bytes()),
                (AGENTS, agents.as_bytes()),
            ],
        );
        let snap = load_snapshot(&dir, "HEAD", "implement the parser");
        assert!(snap.loaded.iter().any(|n| n == XMESHD_RULES));
        assert!(snap.loaded.iter().any(|n| n == AGENTS));
        assert!(snap.block.contains("## Repository Rules: .xmeshd.rules"));
        assert!(snap.block.contains("## Repository Rules: AGENTS.md"));
        assert!(
            snap.block.contains(MARKER.trim_start_matches('\n'))
                || snap.block.contains("…[truncated]")
        );
        assert!(
            snap.block.chars().count() <= BLOCK_CHARS,
            "{}",
            snap.block.chars().count()
        );
        let rules_at = snap
            .block
            .find("## Repository Rules: .xmeshd.rules")
            .unwrap();
        let agents_at = snap.block.find("## Repository Rules: AGENTS.md").unwrap();
        assert!(rules_at < agents_at);
        let rules_body = snap
            .block
            .split("## Repository Rules: .xmeshd.rules\n")
            .nth(1)
            .unwrap()
            .split("## Repository Rules: AGENTS.md")
            .next()
            .unwrap();
        assert!(rules_body.chars().filter(|c| *c == 'r').count() <= PER_FILE_CHARS);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_binary_invalid_utf8_and_symlink_are_skipped() {
        let dir = temp_repo("skip");
        fs::create_dir_all(&dir).unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        fs::write(dir.join(AGENTS), b"   \n").unwrap();
        fs::write(dir.join(XMESHD_RULES), b"ok\0still").unwrap();
        fs::write(dir.join("README.md"), b"readme\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(AGENTS)).unwrap();
        index.add_path(Path::new(XMESHD_RULES)).unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("xmesh", "xmesh@localhost").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let snap = load_snapshot(&dir, "HEAD", "review");
        assert!(snap.block.is_empty(), "{}", snap.block);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_root_symlink_is_ignored() {
        let dir = temp_repo("symlink");
        let repo = git2::Repository::init(&dir).unwrap();
        fs::write(dir.join("README.md"), b"readme rules\n").unwrap();
        std::os::unix::fs::symlink("README.md", dir.join(AGENTS)).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("README.md")).unwrap();
        index.add_path(Path::new(AGENTS)).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("xmesh", "xmesh@localhost").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let snap = load_snapshot(&dir, "HEAD", "review AGENTS.md");
        assert!(snap.loaded.is_empty(), "{:?}", snap.loaded);
        assert!(snap.named.is_empty(), "{}", snap.named);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_utf8_agents_is_skipped() {
        let dir = temp_repo("utf8");
        commit_files(&dir, &[(AGENTS, &[0xff, 0xfe, 0xfd])]);
        let snap = load_snapshot(&dir, "HEAD", "review");
        assert!(snap.loaded.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_named_rule_file_is_attached_up_to_the_named_budget() {
        let dir = temp_repo("named");
        let mut body = String::new();
        for n in 1..=80 {
            body.push_str(&format!("rule line {n}\n"));
        }
        commit_files(&dir, &[(AGENTS, body.as_bytes())]);
        let snap = load_snapshot(&dir, "HEAD", "please open AGENTS.md");
        assert!(snap.named.contains("AGENTS.md"), "{}", snap.named);
        assert!(snap.named.contains("rule line 80"), "{}", snap.named);
        assert!(query_names_file(AGENTS, "please open AGENTS.md"));
        assert!(!query_names_file(AGENTS, "implement the parser"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unnamed_loaded_rules_are_skipped_and_named_ones_are_kept() {
        let loaded = vec![AGENTS.to_string(), XMESHD_RULES.to_string()];
        assert!(skip_unnamed_rule(AGENTS, "fix the parser", &loaded));
        assert!(skip_unnamed_rule(XMESHD_RULES, "fix the parser", &loaded));
        assert!(!skip_unnamed_rule(AGENTS, "read AGENTS.md", &loaded));
        assert!(!skip_unnamed_rule(
            XMESHD_RULES,
            "read .xmeshd.rules",
            &loaded
        ));
        assert!(!skip_unnamed_rule(
            "docs/AGENTS.md",
            "fix the parser",
            &loaded
        ));
    }
}
