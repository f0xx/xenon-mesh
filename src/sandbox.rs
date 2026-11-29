//! One git worktree per chat, so two threads can read two branches of the
//! same repository without sharing a checkout.
//!
//! The directory is `git.sandbox_root`, or `/var/lib/xmeshd/sandboxes` when
//! that is empty. A path on a memory filesystem is refused.

use crate::config::AppConfig;
use std::path::{Path, PathBuf};
use std::process::Command;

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
    root.join(&id.to_hex()[..24])
}

/// Add a worktree for `branch` if this chat does not already have one.
pub fn ensure(repo: &Path, branch: &str, dest: &Path) -> Result<(), String> {
    if !crate::browse::branch_name_ok(branch) {
        return Err("branch name is not usable".into());
    }
    if dest.join(".git").exists() || dest.join("HEAD").exists() {
        if current_branch(dest).as_deref() == Some(branch) {
            return Ok(());
        }
        let _ = Command::new("git")
            .args(["worktree", "remove", "--force"])
            .arg(dest)
            .output();
        let _ = std::fs::remove_dir_all(dest);
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    let git_dir = if repo.join(".git").is_dir() {
        repo.join(".git")
    } else {
        repo.to_path_buf()
    };
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(&git_dir)
        .args(["worktree", "add", "--detach"])
        .arg(dest)
        .arg(branch)
        .output()
        .map_err(|err| err.to_string())?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        return Err(err.chars().take(300).collect());
    }
    // Remember the requested name. A detached worktree has no branch ref.
    let _ = std::fs::write(dest.join(".xmesh-branch"), branch);
    Ok(())
}

fn current_branch(dest: &Path) -> Option<String> {
    std::fs::read_to_string(dest.join(".xmesh-branch"))
        .ok()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
}

pub fn read_file(root: &Path, spec: &str) -> Option<String> {
    let (rel, range) = crate::browse::parse_read_spec(spec).ok()?;
    let path = root.join(&rel);
    if !path.starts_with(root) || !path.is_file() {
        return None;
    }
    let text = std::fs::read_to_string(&path).ok()?;
    let body = crate::browse::format_line_slice(&text, range, 7_000);
    Some(format!("### [CODE: {rel}]\n{body}"))
}

pub fn grep_tree(root: &Path, needle: &str) -> Option<String> {
    let needle = needle.trim();
    if needle.is_empty() || !root.is_dir() {
        return None;
    }
    let low = needle.to_ascii_lowercase();
    let mut hits = Vec::new();
    let mut files = 0usize;
    walk(root, root, &low, &mut hits, &mut files);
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
        if path.is_dir() {
            walk(root, &path, needle, hits, files);
            continue;
        }
        *files += 1;
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let rel = path.strip_prefix(root).unwrap_or(&path).display().to_string();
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
    fn a_memory_path_is_refused() {
        assert!(is_ram_path(Path::new("/tmp/sandboxes")));
        assert!(is_ram_path(Path::new("/dev/shm/sandboxes")));
        assert!(is_ram_path(Path::new("/run/xmeshd")));
        assert!(!is_ram_path(Path::new("/var/lib/xmeshd/sandboxes")));
    }
}
