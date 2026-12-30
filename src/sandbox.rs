//! One git worktree per chat, so two threads can read two branches of the
//! same repository without sharing a checkout.
//!
//! The directory is `git.sandbox_root`, or `/var/lib/xmeshd/sandboxes` when
//! that is empty. A path on a memory filesystem is refused.

use crate::config::AppConfig;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn root(cfg: &AppConfig) -> Result<PathBuf, String> {
    let configured = cfg.git.sandbox_root.trim();
    let path = if configured.is_empty() {
        PathBuf::from("/var/lib/xmeshd/sandboxes")
    } else {
        PathBuf::from(configured)
    };
    if is_ram_path(&path) {
        return Err(format!(
            "{} is on a memory filesystem; set git.sandbox_root to a disk directory",
            path.display()
        ));
    }
    Ok(path)
}

pub fn is_ram_path(path: &Path) -> bool {
    let text = path.to_string_lossy();
    text.starts_with("/tmp")
        || text.starts_with("/dev/shm")
        || text.starts_with("/run/")
        || text == "/run"
}

pub fn repo_for_channel(cfg: &AppConfig, channel: &str, public: bool) -> Option<PathBuf> {
    if channel.starts_with("free/") {
        return None;
    }
    if let Some(name) = channel.strip_prefix("local/") {
        return checkout(cfg, name);
    }
    if let Some(path) = bare_repo(cfg, channel) {
        return Some(path);
    }
    if public && private_checkout(cfg, channel) {
        return None;
    }
    checkout(cfg, channel)
}

fn checkout(cfg: &AppConfig, name: &str) -> Option<PathBuf> {
    for root in &cfg.git.project_roots {
        let child = Path::new(&root.path).join(name);
        if child.join(".git").exists() || child.exists() && is_git(&child) {
            return Some(child);
        }
    }
    None
}

fn private_checkout(cfg: &AppConfig, name: &str) -> bool {
    cfg.git.project_roots.iter().any(|root| {
        crate::storage::normalize_visibility(&root.visibility).unwrap_or("private") == "private"
            && Path::new(&root.path).join(name).is_dir()
    })
}

fn bare_repo(cfg: &AppConfig, channel: &str) -> Option<PathBuf> {
    let bare = cfg.git.bare_repos_root.as_deref()?;
    for candidate in [
        PathBuf::from(bare).join(channel),
        PathBuf::from(bare).join(format!("{channel}.git")),
    ] {
        if is_git(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_git(path: &Path) -> bool {
    path.join("HEAD").is_file() || path.join(".git").exists()
}

pub fn worktree_dir(root: &Path, channel: &str, thread: &str) -> PathBuf {
    let id = blake3::hash(format!("{channel}\n{thread}").as_bytes());
    root.join(crate::text::until(&id.to_hex(), 24))
}

/// Add a worktree for `branch` if this chat does not already have one.
/// A healthy checkout switches in place. A missing directory with leftover
/// git metadata is pruned, then added again. The daemon cwd is `/`, so every
/// `git worktree` call names the repository with `-C`.
pub fn ensure(repo: &Path, branch: &str, dest: &Path) -> Result<(), String> {
    if !crate::browse::branch_name_ok(branch) {
        return Err("branch name is not usable".into());
    }
    if worktree_ready(dest) {
        if current_branch(dest).as_deref() == Some(branch) {
            return Ok(());
        }
        checkout_in_worktree(dest, branch, true)?;
        let _ = std::fs::write(dest.join(".xmesh-branch"), branch);
        return Ok(());
    }
    recreate_worktree(repo, dest, branch, true)
}

fn git(repo: &Path) -> Command {
    if repo.join("HEAD").is_file() && repo.join("objects").is_dir() {
        crate::git_cmd::git_dir(repo)
    } else {
        crate::git_cmd::at(repo)
    }
}

/// `git worktree` must name the repository. The daemon runs with cwd `/`.
fn git_worktree(repo: &Path) -> Command {
    crate::git_cmd::at(repo)
}

fn worktree_ready(dest: &Path) -> bool {
    if !dest.is_dir() {
        return false;
    }
    if !dest.join(".git").exists() && !dest.join("HEAD").exists() {
        return false;
    }
    crate::git_cmd::at(dest)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim() == "true")
        .unwrap_or(false)
}

fn attached_head(dest: &Path) -> Option<String> {
    crate::git_cmd::at(dest)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn checkout_in_worktree(dest: &Path, branch: &str, detach: bool) -> Result<(), String> {
    let mut cmd = crate::git_cmd::at(dest);
    cmd.args(["checkout", "-f"]);
    if detach {
        cmd.arg("--detach");
    }
    let output = cmd.arg(branch).output().map_err(|err| err.to_string())?;
    git_text(output).map(|_| ())
}

/// Git allows one attached checkout of a branch. Another chat that needs
/// that branch detaches the holder, then attaches it here.
fn release_branch_elsewhere(repo: &Path, branch: &str, dest: &Path) -> Result<(), String> {
    let Some(holder) = branch_holder(repo, branch)? else {
        return Ok(());
    };
    if same_worktree(&holder, dest) {
        return Ok(());
    }
    if !worktree_ready(&holder) {
        return worktree_prune(repo);
    }
    checkout_in_worktree(&holder, "HEAD", true)
}

fn branch_holder(repo: &Path, branch: &str) -> Result<Option<PathBuf>, String> {
    let output = git_worktree(repo)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .map_err(|err| err.to_string())?;
    let text = git_text(output)?;
    let want = format!("branch refs/heads/{branch}");
    let mut current: Option<PathBuf> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(PathBuf::from(path));
        } else if line == want {
            return Ok(current);
        } else if line.is_empty() {
            current = None;
        }
    }
    Ok(None)
}

fn same_worktree(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn worktree_prune(repo: &Path) -> Result<(), String> {
    let output = git_worktree(repo)
        .args(["worktree", "prune"])
        .output()
        .map_err(|err| err.to_string())?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Git can exit 0 after "error: failed to delete ... Permission denied".
    // The missing worktree then stays registered and the next add fails.
    if !output.status.success() || prune_reported_error(&stderr) {
        return Err(stderr.chars().take(400).collect());
    }
    Ok(())
}

fn prune_reported_error(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim();
        line.starts_with("error:") || line.contains("Permission denied")
    })
}

fn recreate_worktree(repo: &Path, dest: &Path, branch: &str, detach: bool) -> Result<(), String> {
    if dest.exists() {
        let _ = git_worktree(repo)
            .args(["worktree", "remove", "--force"])
            .arg(dest)
            .output();
        if dest.exists() {
            std::fs::remove_dir_all(dest).map_err(|err| err.to_string())?;
        }
    }
    worktree_prune(repo)?;
    if !detach {
        release_branch_elsewhere(repo, branch, dest)?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let mut cmd = git_worktree(repo);
    cmd.args(["worktree", "add"]);
    if detach {
        cmd.arg("--detach");
    }
    let output = cmd
        .arg(dest)
        .arg(branch)
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr)
            .chars()
            .take(400)
            .collect());
    }
    // Remember the requested name. A detached worktree has no branch ref.
    let _ = std::fs::write(dest.join(".xmesh-branch"), branch);
    Ok(())
}

fn git_text(output: std::process::Output) -> Result<String, String> {
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    Err(err.chars().take(400).collect())
}

pub fn list_branches(repo: &Path) -> Result<Vec<String>, String> {
    let output = git(repo)
        .args(["for-each-ref", "--format=%(refname:short)", "refs/heads"])
        .output()
        .map_err(|err| err.to_string())?;
    let text = git_text(output)?;
    let mut names: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|name| crate::browse::branch_name_ok(name))
        .map(str::to_string)
        .collect();
    names.sort();
    names.dedup();
    Ok(names)
}

pub fn create_branch(repo: &Path, name: &str, from: &str) -> Result<(), String> {
    if !crate::browse::branch_name_ok(name) || !crate::browse::branch_name_ok(from) {
        return Err("branch name is not usable".into());
    }
    let output = git(repo)
        .args(["branch", name, from])
        .output()
        .map_err(|err| err.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&output.stderr);
    if err.contains("already exists") {
        return Ok(());
    }
    Err(err.chars().take(400).collect())
}

/// Check the branch out in this chat's worktree so merge and rebase have a
/// branch to update. A healthy checkout switches in place. A missing
/// directory with leftover git metadata is pruned, then added again.
pub fn ensure_attached(repo: &Path, branch: &str, dest: &Path) -> Result<(), String> {
    if !crate::browse::branch_name_ok(branch) {
        return Err("branch name is not usable".into());
    }
    if worktree_ready(dest) {
        if attached_head(dest).as_deref() == Some(branch) {
            let _ = std::fs::write(dest.join(".xmesh-branch"), branch);
            return Ok(());
        }
        release_branch_elsewhere(repo, branch, dest)?;
        checkout_in_worktree(dest, branch, false)?;
        let _ = std::fs::write(dest.join(".xmesh-branch"), branch);
        return Ok(());
    }
    recreate_worktree(repo, dest, branch, false)
}

pub fn merge_branch(dest: &Path, branch: &str) -> Result<String, String> {
    if !crate::browse::branch_name_ok(branch) {
        return Err("branch name is not usable".into());
    }
    let output = crate::git_cmd::at(dest)
        .args(["merge", "--no-edit", branch])
        .output()
        .map_err(|err| err.to_string())?;
    git_text(output)
}

pub fn rebase_onto(dest: &Path, onto: &str) -> Result<String, String> {
    if !crate::browse::branch_name_ok(onto) {
        return Err("branch name is not usable".into());
    }
    let output = crate::git_cmd::at(dest)
        .args(["rebase", onto])
        .output()
        .map_err(|err| err.to_string())?;
    git_text(output)
}

/// Apply `diff` on `branch` in this chat's worktree and commit it there.
/// A path that leaves the worktree is refused. The error text is the git
/// message, so the panel can show why nothing landed.
pub fn apply_approved(
    repo: &Path,
    branch: &str,
    dest: &Path,
    diff: &str,
) -> Result<String, String> {
    apply_with_message(repo, branch, dest, diff, "Apply approved diff")
}

/// Same write path as human Approve, with a `Reviewed-by` trailer for DR-84.
pub fn apply_reviewed(
    repo: &Path,
    branch: &str,
    dest: &Path,
    diff: &str,
    auditor_seat: &str,
) -> Result<String, String> {
    let seat = auditor_seat.trim();
    let message = if seat.is_empty() {
        "Apply approved diff".to_string()
    } else {
        format!("Apply approved diff\n\nReviewed-by: {seat}")
    };
    apply_with_message(repo, branch, dest, diff, &message)
}

fn apply_with_message(
    repo: &Path,
    branch: &str,
    dest: &Path,
    diff: &str,
    message: &str,
) -> Result<String, String> {
    let diff = crate::exec_sandbox::patch_body(diff);
    if diff.is_empty() {
        return Err("there is no diff to apply".into());
    }
    if diff.len() > 400_000 {
        return Err("the diff is too large to apply from the panel".into());
    }
    if !crate::browse::branch_name_ok(branch) {
        return Err("branch name is not usable".into());
    }
    diff_paths_stay_inside(diff)?;
    ensure_attached(repo, branch, dest)?;
    let aligned = crate::ir::align_diff_in_repo(dest, diff).map_err(|err| err.to_string())?;
    git_apply(dest, &aligned, true)?;
    git_apply(dest, &aligned, false)?;
    let added = crate::git_cmd::at_worktree(repo, dest)
        .args(["add", "-A"])
        .output()
        .map_err(|err| err.to_string())?;
    if !added.status.success() {
        return Err(git_err(&added));
    }
    let commit = crate::git_cmd::at_worktree(repo, dest)
        .args([
            "-c",
            "user.name=xmeshd",
            "-c",
            "user.email=xmeshd@localhost",
            "commit",
            "-m",
            message,
        ])
        .output()
        .map_err(|err| err.to_string())?;
    if !commit.status.success() {
        let err = format!(
            "{} {}",
            String::from_utf8_lossy(&commit.stderr),
            String::from_utf8_lossy(&commit.stdout)
        );
        if err.contains("nothing to commit") || err.contains("nothing added") {
            return Ok(format!("the patch is already present on `{branch}`"));
        }
        return Err(err.chars().take(800).collect());
    }
    let sha = crate::git_cmd::at_worktree(repo, dest)
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .map_err(|err| err.to_string())?;
    let sha = String::from_utf8_lossy(&sha.stdout).trim().to_string();
    Ok(format!("applied onto `{branch}` as {sha}"))
}

fn diff_paths_stay_inside(diff: &str) -> Result<(), String> {
    for line in diff.lines() {
        let rel = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("--- a/"))
            .map(|rest| rest.split_whitespace().next().unwrap_or(""));
        let Some(rel) = rel else {
            continue;
        };
        if rel.is_empty() || rel == "/dev/null" || rel == "dev/null" {
            continue;
        }
        if rel.contains("..") || rel.starts_with('/') || rel.contains('\\') {
            return Err(format!("diff path `{rel}` leaves the repository"));
        }
    }
    Ok(())
}

fn git_apply(dest: &Path, diff: &str, check: bool) -> Result<(), String> {
    let mut args = vec!["apply", "--whitespace=nowarn"];
    if check {
        args.push("--check");
    }
    args.push("-");
    let mut child = crate::git_cmd::at(dest)
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())?;
    let mut stdin = child.stdin.take().ok_or("git apply closed stdin")?;
    stdin
        .write_all(diff.as_bytes())
        .map_err(|err| err.to_string())?;
    drop(stdin);
    let output = child.wait_with_output().map_err(|err| err.to_string())?;
    if output.status.success() {
        return Ok(());
    }
    let err = git_err(&output);
    if err.is_empty() {
        Err("the patch does not apply".into())
    } else {
        Err(err)
    }
}

fn git_err(output: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&output.stderr);
    let text = err.trim();
    if text.is_empty() {
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .chars()
            .take(800)
            .collect()
    } else {
        text.chars().take(800).collect()
    }
}

pub fn compare(repo: &Path, left: &str, right: &str) -> Result<String, String> {
    if !crate::browse::branch_name_ok(left) || !crate::browse::branch_name_ok(right) {
        return Err("branch name is not usable".into());
    }
    let output = git(repo)
        .args(["diff", "--no-color", left, right])
        .output()
        .map_err(|err| err.to_string())?;
    let text = git_text(output)?;
    Ok(text.chars().take(80_000).collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewFile {
    pub path: String,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewOutcome {
    pub files: Vec<ReviewFile>,
    pub apply_error: String,
}

/// Side-by-side review of `branch` against the candidate patch.
/// The extract is ephemeral. The chat worktree is not written.
pub fn review_patch(repo: &Path, branch: &str, diff: &str) -> Result<ReviewOutcome, String> {
    let diff = crate::exec_sandbox::patch_body(diff);
    if diff.is_empty() {
        return Err("there is no diff to review".into());
    }
    let git_ref = if branch.trim().is_empty() || branch.trim() == "HEAD" {
        "HEAD"
    } else {
        if !crate::browse::branch_name_ok(branch) {
            return Err("branch name is not usable".into());
        }
        branch.trim()
    };
    diff_paths_stay_inside(diff)?;
    let Some(tree) = crate::ir::tree_oid(repo, git_ref) else {
        return Err("target tree is unavailable".into());
    };
    let work = std::env::temp_dir().join(format!(
        "xmesh-review-{}-{}",
        std::process::id(),
        crate::storage::now_ms()
    ));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|err| err.to_string())?;
    let result = (|| {
        crate::exec_sandbox::checkout_tree(repo, &tree, &work)?;
        let paths = review_paths(diff);
        let mut before = Vec::new();
        for path in &paths {
            before.push((path.clone(), read_review_file(&work, path)));
        }
        let applied = crate::exec_sandbox::apply_patch(&work, diff);
        let mut files = Vec::new();
        for (path, old) in before {
            let new = if applied.is_ok() {
                read_review_file(&work, &path)
            } else {
                String::new()
            };
            files.push(ReviewFile {
                path,
                before: old,
                after: new,
            });
        }
        Ok(ReviewOutcome {
            files,
            apply_error: applied.err().unwrap_or_default(),
        })
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn review_paths(diff: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in diff.lines() {
        let rel = line
            .strip_prefix("+++ b/")
            .or_else(|| line.strip_prefix("--- a/"))
            .unwrap_or("")
            .split_whitespace()
            .next()
            .unwrap_or("");
        if rel.is_empty() || rel == "/dev/null" {
            continue;
        }
        if !paths.iter().any(|have| have == rel) {
            paths.push(rel.to_string());
        }
    }
    paths
}

fn read_review_file(root: &Path, rel: &str) -> String {
    let Some(path) = confined(root, &root.join(rel)) else {
        return String::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return "binary file, not shown".into();
    }
    String::from_utf8_lossy(&bytes)
        .chars()
        .take(32_000)
        .collect()
}

pub fn prepare_agent_branch(
    cfg: &AppConfig,
    repo: &Path,
    channel: &str,
    thread: &str,
) -> Result<(PathBuf, String), String> {
    let sb_root = root(cfg)?;
    let wt = worktree_dir(&sb_root, channel, thread);
    let safe_ch: String = channel
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let safe_th: String = thread
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let branch = format!("agent/{safe_ch}-{safe_th}");
    create_branch(repo, &branch, "HEAD")?;
    ensure_attached(repo, &branch, &wt)?;
    Ok((wt, branch))
}

fn current_branch(dest: &Path) -> Option<String> {
    std::fs::read_to_string(dest.join(".xmesh-branch"))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

fn confined(root: &Path, path: &Path) -> Option<std::path::PathBuf> {
    let root = std::fs::canonicalize(root).ok()?;
    let canon = std::fs::canonicalize(path).ok()?;
    if canon.starts_with(&root) {
        Some(canon)
    } else {
        None
    }
}

pub fn read_file(root: &Path, spec: &str) -> Option<String> {
    let (rel, range) = crate::browse::parse_read_spec(spec).ok()?;
    let path = confined(root, &root.join(&rel))?;
    if !path.is_file() {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Some("binary file, not shown".into());
    }
    let text = String::from_utf8(bytes).ok()?;
    let body = crate::browse::format_line_slice(&text, range, 12_000);
    Some(format!("### [CODE: {rel}]\n{body}"))
}

pub fn symbol_tree(root: &Path, query: &str) -> Option<String> {
    let query = query.trim();
    if query.is_empty() || !root.is_dir() {
        return None;
    }
    let root = std::fs::canonicalize(root).ok()?;
    let low = query.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut files = 0usize;
    symbol_walk(&root, &root, &low, &mut hits, &mut files);
    if hits.is_empty() {
        None
    } else {
        Some(format!("symbol hits\n{}", hits.join("\n")))
    }
}

fn symbol_walk(root: &Path, dir: &Path, needle: &str, hits: &mut Vec<String>, files: &mut usize) {
    if *files >= 400 || hits.len() >= 40 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if hits.len() >= 40 || *files >= 400 {
            return;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" || name == "target" || name == "node_modules" || name == ".xmesh-branch" {
            continue;
        }
        let Some(path) = confined(root, &path) else {
            continue;
        };
        if path.is_dir() {
            symbol_walk(root, &path, needle, hits, files);
            continue;
        }
        *files += 1;
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        if rel.to_ascii_lowercase().contains(needle) {
            hits.push(format!("{rel}: path"));
            if hits.len() >= 40 {
                return;
            }
        }
        if crate::ir::extract::language_for_path(&rel).is_none() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.len() > 1_000_000 || bytes.iter().take(8192).any(|b| *b == 0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let extracted = crate::ir::extract::extract(&rel, &text);
        for symbol in extracted.symbols {
            if symbol.name.to_ascii_lowercase().contains(needle) {
                hits.push(format!(
                    "{rel}:{} {} {}",
                    symbol.full_span.start_line,
                    symbol.kind.as_str(),
                    symbol.name
                ));
                if hits.len() >= 40 {
                    return;
                }
            }
        }
    }
}

pub fn grep_tree(root: &Path, needle: &str) -> Option<String> {
    let needle = needle.trim();
    if needle.is_empty() || !root.is_dir() {
        return None;
    }
    let root = std::fs::canonicalize(root).ok()?;
    let low = needle.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut files = 0usize;
    walk(&root, &root, &low, &mut hits, &mut files);
    if hits.is_empty() {
        None
    } else {
        Some(hits.join("\n"))
    }
}

fn walk(root: &Path, dir: &Path, needle: &str, hits: &mut Vec<String>, files: &mut usize) {
    if *files >= 400 || hits.len() >= 40 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if hits.len() >= 40 || *files >= 400 {
            return;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == ".git" || name == "target" || name == "node_modules" || name == ".xmesh-branch" {
            continue;
        }
        let Some(path) = confined(root, &path) else {
            continue;
        };
        if path.is_dir() {
            walk(root, &path, needle, hits, files);
            continue;
        }
        *files += 1;
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if meta.len() > 1_000_000 {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        if bytes.iter().take(8192).any(|b| *b == 0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .display()
            .to_string();
        for (idx, line) in text.lines().enumerate() {
            if line.to_ascii_lowercase().contains(needle) {
                hits.push(format!("{rel}:{:>5}|{}", idx + 1, line.trim()));
                if hits.len() >= 40 {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_named_branch_can_be_forked_and_compared() {
        let root = std::env::temp_dir().join(format!("xmesh-git-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "one"]);
        create_branch(&root, "feature", "main").unwrap();
        let names = list_branches(&root).unwrap();
        assert!(names.contains(&"feature".to_string()));
        std::fs::write(root.join("a.txt"), "two\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "two"]);
        let diff = compare(&root, "feature", "main").unwrap();
        assert!(diff.contains("two"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_approved_diff_lands_on_the_selected_branch() {
        let root = std::env::temp_dir().join(format!("xmesh-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let dest = root.join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "one"]);
        create_branch(&repo, "feature", "main").unwrap();
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-one
+two
";
        let review = review_patch(&repo, "feature", patch).unwrap();
        assert!(review.apply_error.is_empty(), "{}", review.apply_error);
        assert_eq!(review.files.len(), 1);
        assert_eq!(review.files[0].path, "a.txt");
        assert_eq!(review.files[0].before, "one\n");
        assert_eq!(review.files[0].after, "two\n");
        let text = apply_approved(&repo, "feature", &dest, patch).unwrap();
        assert!(text.contains("feature"), "{text}");
        let body = std::fs::read_to_string(dest.join("a.txt")).unwrap();
        assert_eq!(body, "two\n");
        let escaped = apply_approved(&repo, "feature", &dest, "+++ b/../../etc/passwd\n");
        assert!(escaped.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mid_file_insert_without_trailing_context_still_applies() {
        let root = std::env::temp_dir().join(format!("xmesh-mid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        let dest = root.join("wt");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-b", "main"]);
        git_ok(&repo, &["config", "user.email", "test@example.com"]);
        git_ok(&repo, &["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "keep\nmid\ntail\n").unwrap();
        git_ok(&repo, &["add", "a.txt"]);
        git_ok(&repo, &["commit", "-m", "seed"]);
        create_branch(&repo, "feature", "main").unwrap();
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,3 @@
 keep
 mid
+added
";
        let review = review_patch(&repo, "feature", patch).unwrap();
        assert!(review.apply_error.is_empty(), "{}", review.apply_error);
        assert_eq!(review.files[0].after, "keep\nmid\nadded\ntail\n");
        apply_approved(&repo, "feature", &dest, patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join("a.txt")).unwrap(),
            "keep\nmid\nadded\ntail\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    fn seed_repo(repo: &Path) {
        std::fs::create_dir_all(repo).unwrap();
        git_ok(repo, &["init", "-b", "main"]);
        git_ok(repo, &["config", "user.email", "test@example.com"]);
        git_ok(repo, &["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "one\n").unwrap();
        git_ok(repo, &["add", "a.txt"]);
        git_ok(repo, &["commit", "-m", "one"]);
        create_branch(repo, "feature", "main").unwrap();
    }

    fn seed_bare(root: &Path) -> std::path::PathBuf {
        let work = root.join("work");
        seed_repo(&work);
        let bare = root.join("repo.git");
        let cloned = Command::new("git")
            .args(["clone", "--bare"])
            .arg(&work)
            .arg(&bare)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );
        bare
    }

    fn worktree_list(repo: &Path) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["worktree", "list"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    #[test]
    fn an_attached_worktree_switches_branch_in_place() {
        let root = std::env::temp_dir().join(format!("xmesh-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = seed_bare(&root);
        let dest = root.join("wt");
        ensure_attached(&repo, "main", &dest).unwrap();
        let gitdir = std::fs::read_to_string(dest.join(".git")).unwrap();
        ensure_attached(&repo, "feature", &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join(".git")).unwrap(), gitdir);
        let head = Command::new("git")
            .arg("-C")
            .arg(&dest)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feature");
        let listed = worktree_list(&repo);
        assert!(listed.contains(dest.to_str().unwrap()), "{listed}");
        assert!(!listed.contains("prunable"), "{listed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_treats_a_permission_error_as_failure_even_when_git_exits_zero() {
        assert!(prune_reported_error(
            "Removing worktrees/x: gitdir file points to non-existent location\nerror: failed to delete 'worktrees/x': Permission denied\n"
        ));
        assert!(!prune_reported_error(
            "Removing worktrees/x: gitdir file points to non-existent location\n"
        ));
    }

    #[test]
    fn a_missing_registered_worktree_is_pruned_then_reattached() {
        let root = std::env::temp_dir().join(format!("xmesh-prune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = seed_bare(&root);
        let dest = root.join("wt");
        ensure_attached(&repo, "main", &dest).unwrap();
        std::fs::remove_dir_all(&dest).unwrap();
        let stale = worktree_list(&repo);
        assert!(stale.contains("prunable"), "{stale}");
        ensure_attached(&repo, "feature", &dest).unwrap();
        assert!(dest.join("a.txt").is_file());
        let head = Command::new("git")
            .arg("-C")
            .arg(&dest)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feature");
        let listed = worktree_list(&repo);
        assert!(!listed.contains("prunable"), "{listed}");
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-one
+two
";
        let text = apply_approved(&repo, "feature", &dest, patch).unwrap();
        assert!(text.contains("feature"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_chat_can_attach_a_branch_held_by_another_worktree() {
        let root = std::env::temp_dir().join(format!("xmesh-share-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let repo = seed_bare(&root);
        let first = root.join("wt-a");
        let second = root.join("wt-b");
        ensure_attached(&repo, "feature", &first).unwrap();
        ensure_attached(&repo, "feature", &second).unwrap();
        let head = Command::new("git")
            .arg("-C")
            .arg(&second)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), "feature");
        let held = Command::new("git")
            .arg("-C")
            .arg(&first)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&held.stdout).trim(), "HEAD");
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-one
+two
";
        let text = apply_approved(&repo, "feature", &second, patch).unwrap();
        assert!(text.contains("feature"), "{text}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_detached_worktree_recovers_after_the_checkout_directory_disappears() {
        let root = std::env::temp_dir().join(format!("xmesh-detach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let bare = seed_bare(&root);
        let dest = root.join("wt");
        ensure(&bare, "main", &dest).unwrap();
        std::fs::remove_dir_all(&dest).unwrap();
        ensure(&bare, "feature", &dest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join(".xmesh-branch")).unwrap(),
            "feature"
        );
        ensure(&bare, "main", &dest).unwrap();
        assert_eq!(
            std::fs::read_to_string(dest.join(".xmesh-branch")).unwrap(),
            "main"
        );
        let listed = worktree_list(&bare);
        assert!(listed.contains(dest.to_str().unwrap()), "{listed}");
        assert!(!listed.contains("prunable"), "{listed}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_memory_path_is_refused() {
        assert!(is_ram_path(Path::new("/tmp/sandboxes")));
        assert!(is_ram_path(Path::new("/dev/shm/sandboxes")));
        assert!(is_ram_path(Path::new("/run/xmeshd")));
        assert!(!is_ram_path(Path::new("/var/lib/xmeshd/sandboxes")));
    }

    fn git_ok(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn a_shared_bare_root_and_a_local_checkout_both_resolve() {
        let root = std::env::temp_dir().join(format!("xmesh-roots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bare_root = root.join("bare");
        let work = root.join("work");
        let checkout = root.join("projects").join("app");
        std::fs::create_dir_all(bare_root.join("group")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&checkout).unwrap();
        git_ok(&work, &["init", "-b", "main"]);
        git_ok(&work, &["config", "user.email", "test@example.com"]);
        git_ok(&work, &["config", "user.name", "test"]);
        std::fs::write(work.join("readme.txt"), "from the bare tree\n").unwrap();
        git_ok(&work, &["add", "readme.txt"]);
        git_ok(&work, &["commit", "-m", "one"]);
        let bare = bare_root.join("group").join("seabattle");
        let cloned = Command::new("git")
            .args(["clone", "--bare"])
            .arg(&work)
            .arg(&bare)
            .output()
            .unwrap();
        assert!(
            cloned.status.success(),
            "{}",
            String::from_utf8_lossy(&cloned.stderr)
        );

        git_ok(&checkout, &["init", "-b", "main"]);
        git_ok(&checkout, &["config", "user.email", "test@example.com"]);
        git_ok(&checkout, &["config", "user.name", "test"]);
        std::fs::write(checkout.join("local.txt"), "from the local checkout\n").unwrap();
        git_ok(&checkout, &["add", "local.txt"]);
        git_ok(&checkout, &["commit", "-m", "local"]);

        let cluster = root.join("cluster.yaml");
        std::fs::write(
            &cluster,
            format!(
                "node:\n  id: node-a\n  mode: node\n  listen_addr: \"127.0.0.1:8443\"\n  hmac_secret_path: \"/tmp/hmac.key\"\nstorage:\n  primary_url: null\n  fallback_sqlite: \"/tmp/mesh.db\"\ngit:\n  bare_repos_root: \"{}\"\n  project_roots:\n    - path: \"{}\"\n      visibility: private\n",
                bare_root.display(),
                root.join("projects").display()
            ),
        )
        .unwrap();
        let cfg = crate::config::AppConfig::load(cluster.to_str().unwrap(), "/no/such/local.yaml")
            .unwrap();

        let shared = repo_for_channel(&cfg, "group/seabattle", true).expect("bare repo");
        assert_eq!(shared, bare);
        let text =
            crate::ir::read_range(&shared, "HEAD", "readme.txt", 1, 20_000).expect("bare read");
        assert!(text.contains("from the bare tree"), "{text}");

        let local = repo_for_channel(&cfg, "local/app", false).expect("local checkout");
        assert_eq!(local, checkout);
        let local_text =
            crate::ir::read_range(&local, "HEAD", "local.txt", 1, 20_000).expect("local read");
        assert!(
            local_text.contains("from the local checkout"),
            "{local_text}"
        );

        let found = crate::git_sync::discover_bare_repos(&bare_root);
        assert!(
            found.iter().any(|(ns, _)| ns == "group/seabattle"),
            "{found:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn read_and_grep_refuse_a_symlink_that_leaves_the_tree() {
        let root = std::env::temp_dir().join(format!("xmesh-link-{}", std::process::id()));
        let outside = std::env::temp_dir().join(format!("xmesh-out-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), "hidden needle\n").unwrap();
        let _ = std::os::unix::fs::symlink(outside.join("secret.txt"), root.join("leak.txt"));
        assert!(read_file(&root, "leak.txt").is_none());
        assert!(grep_tree(&root, "hidden needle").is_none());
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn a_named_binary_read_is_not_shown() {
        let root = std::env::temp_dir().join(format!("xmesh-bin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("blob.bin"), b"abc\0def").unwrap();
        let shown = read_file(&root, "blob.bin").unwrap();
        assert_eq!(shown, "binary file, not shown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
