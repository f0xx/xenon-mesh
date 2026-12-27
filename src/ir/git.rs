//! Read a Git tree without checking it out.
//!
//! Blob bodies are read in batches. `git cat-file --batch` is one process
//! per batch. libgit2 is the fallback when `git` is not on `PATH`.

use anyhow::{Context, Result};
use git2::{ObjectType, Repository, TreeWalkMode, TreeWalkResult};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

#[derive(Clone)]
pub struct TreeFile {
    pub path: String,
    pub oid: Vec<u8>,
}

/// Bare repos in this lab are owned by `git:git`. The daemon user is not that
/// owner. Callers still only open paths named in the config.
pub fn allow_other_owners() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe {
        let _ = git2::opts::set_verify_owner_validation(false);
    });
}

fn open_repo(repo_path: &Path) -> Result<Repository> {
    allow_other_owners();
    Repository::open(repo_path).with_context(|| format!("opening {}", repo_path.display()))
}

pub fn tree_oid(repo_path: &Path, git_ref: &str) -> Option<String> {
    resolve_tree(repo_path, git_ref).ok().map(|(oid, _)| oid)
}

pub fn resolve_tree(repo_path: &Path, git_ref: &str) -> Result<(String, Vec<TreeFile>)> {
    let repo = open_repo(repo_path)?;
    let object = repo
        .revparse_single(git_ref)
        .with_context(|| format!("resolving {git_ref}"))?;
    let tree = object.peel_to_tree().context("peeling the ref to a tree")?;
    let mut files = Vec::new();
    tree.walk(TreeWalkMode::PreOrder, |dir, entry| {
        if entry.kind() == Some(ObjectType::Blob) {
            let name = entry.name().unwrap_or("");
            if !name.is_empty() {
                let path = if dir.is_empty() {
                    name.to_string()
                } else {
                    format!("{dir}{name}")
                };
                files.push(TreeFile {
                    path,
                    oid: entry.id().as_bytes().to_vec(),
                });
            }
        }
        TreeWalkResult::Ok
    })?;
    Ok((hex(tree.id().as_bytes()), files))
}

pub fn read_blobs(repo_path: &Path, oids: &[String]) -> Vec<(String, Vec<u8>)> {
    if oids.is_empty() {
        return Vec::new();
    }
    if let Some(batch) = cat_file_batch(repo_path, oids) {
        return batch;
    }
    git2_blobs(repo_path, oids)
}

fn cat_file_batch(repo_path: &Path, oids: &[String]) -> Option<Vec<(String, Vec<u8>)>> {
    let mut child = Command::new("git")
        .args([
            "-c",
            "safe.directory=*",
            "-C",
            repo_path.to_str()?,
            "cat-file",
            "--batch",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    {
        let stdin = child.stdin.as_mut()?;
        for oid in oids {
            writeln!(stdin, "{oid}").ok()?;
        }
    }
    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let mut out = Vec::with_capacity(oids.len());
    for oid in oids {
        let mut header = String::new();
        if reader.read_line(&mut header).ok()? == 0 {
            break;
        }
        if header.contains(" missing") {
            continue;
        }
        let mut parts = header.split_whitespace();
        let _ = parts.next();
        let _kind = parts.next();
        let size: usize = parts.next()?.parse().ok()?;
        if size > 256 * 1024 {
            let mut skipped = vec![0u8; size];
            std::io::Read::read_exact(&mut reader, &mut skipped).ok()?;
            let mut nl = [0u8; 1];
            let _ = std::io::Read::read_exact(&mut reader, &mut nl);
            continue;
        }
        let mut body = vec![0u8; size];
        std::io::Read::read_exact(&mut reader, &mut body).ok()?;
        let mut nl = [0u8; 1];
        let _ = std::io::Read::read_exact(&mut reader, &mut nl);
        out.push((oid.clone(), body));
    }
    let _ = child.wait();
    Some(out)
}

fn git2_blobs(repo_path: &Path, oids: &[String]) -> Vec<(String, Vec<u8>)> {
    allow_other_owners();
    let Ok(repo) = Repository::open(repo_path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for oid in oids {
        let Ok(id) = git2::Oid::from_str(oid) else {
            continue;
        };
        let Ok(blob) = repo.find_blob(id) else {
            continue;
        };
        if blob.size() > 256 * 1024 {
            continue;
        }
        out.push((oid.clone(), blob.content().to_vec()));
    }
    out
}

pub fn read_range(
    repo_path: &Path,
    git_ref: &str,
    path: &str,
    start: u32,
    end: u32,
) -> Option<String> {
    let (_tree, files) = resolve_tree(repo_path, git_ref).ok()?;
    let file = files.iter().find(|file| file.path == path)?;
    let oid = hex(&file.oid);
    let (_id, bytes) = read_blobs(repo_path, &[oid]).into_iter().next()?;
    if bytes.iter().take(8192).any(|byte| *byte == 0) {
        return Some("binary file, not shown".into());
    }
    let text = String::from_utf8_lossy(&bytes);
    let start = start.max(1);
    let whole = end >= start.saturating_add(10_000);
    let range = if whole {
        None
    } else {
        Some((start as usize, end as usize))
    };
    let body = crate::browse::format_line_slice(&text, range, 32_000);
    if body.trim().is_empty() || body.starts_with("file has ") {
        None
    } else {
        Some(body)
    }
}

/// Search file contents in a tree. Path names that contain the needle are read first.
/// At most 40 hits. `None` means the repository could not be opened.
pub fn grep_repo(repo_path: &Path, git_ref: &str, needle: &str) -> Option<String> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Some("empty search pattern".into());
    }
    let low = needle.to_ascii_lowercase();
    let (_tree, mut files) = resolve_tree(repo_path, git_ref).ok()?;
    files.sort_by_key(|file| {
        if file.path.to_ascii_lowercase().contains(&low) {
            0
        } else {
            1
        }
    });
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for file in &files {
        if hits.len() >= 40 || scanned >= 250 {
            break;
        }
        if skipped_path(&file.path) {
            continue;
        }
        let path_hit = file.path.to_ascii_lowercase().contains(&low);
        if !path_hit && scanned >= 180 {
            continue;
        }
        let oid = hex(&file.oid);
        let Some((_, bytes)) = read_blobs(repo_path, &[oid]).into_iter().next() else {
            continue;
        };
        if bytes.len() > 256 * 1024 || bytes.iter().take(8192).any(|byte| *byte == 0) {
            if path_hit {
                hits.push(format!(
                    "{}: path matches (binary or large file skipped)",
                    file.path
                ));
            }
            continue;
        }
        scanned += 1;
        let text = String::from_utf8_lossy(&bytes);
        let mut in_file = 0usize;
        for (idx, line) in text.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&low) {
                hits.push(format!("{}:{:>5}|{}", file.path, idx + 1, line.trim()));
                in_file += 1;
                if hits.len() >= 40 || in_file >= 12 {
                    break;
                }
            }
        }
        if path_hit && in_file == 0 {
            hits.push(format!(
                "{}: path matches ({} lines)",
                file.path,
                text.lines().count()
            ));
        }
    }
    let mut out = if hits.is_empty() {
        format!("No matches for `{needle}` in `{git_ref}`.")
    } else {
        hits.join("\n")
    };
    if hits.len() >= 40 {
        out.push_str("\n…[stopped at 40 matches]\n");
    }
    Some(out)
}

/// Match a query against the IR symbol table of one resolved tree.
pub fn symbol_search(repo_path: &Path, git_ref: &str, query: &str) -> Option<String> {
    let query = query.trim();
    if query.is_empty() {
        return Some("empty search pattern".into());
    }
    let low = query.to_ascii_lowercase();
    let (_tree, files) = resolve_tree(repo_path, git_ref).ok()?;
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for file in &files {
        if hits.len() >= 40 || scanned >= 250 {
            break;
        }
        if skipped_path(&file.path) {
            continue;
        }
        let path_hit = file.path.to_ascii_lowercase().contains(&low);
        if path_hit {
            hits.push(format!("{}: path", file.path));
            if hits.len() >= 40 {
                break;
            }
        }
        if crate::ir::extract::language_for_path(&file.path).is_none() {
            continue;
        }
        let oid = hex(&file.oid);
        let Some((_, bytes)) = read_blobs(repo_path, &[oid]).into_iter().next() else {
            continue;
        };
        if bytes.len() > 256 * 1024 || bytes.iter().take(8192).any(|byte| *byte == 0) {
            continue;
        }
        scanned += 1;
        let text = String::from_utf8_lossy(&bytes);
        let extracted = crate::ir::extract::extract(&file.path, &text);
        for symbol in extracted.symbols {
            if symbol.name.to_ascii_lowercase().contains(&low) {
                hits.push(format!(
                    "{}:{} {} {}",
                    file.path,
                    symbol.full_span.start_line,
                    symbol.kind.as_str(),
                    symbol.name
                ));
                if hits.len() >= 40 {
                    break;
                }
            }
        }
    }
    if hits.is_empty() {
        None
    } else {
        Some(format!("symbol hits\n{}", hits.join("\n")))
    }
}

pub fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0xf) as usize] as char);
    }
    out
}

pub fn source_extension(path: &str) -> bool {
    crate::ir::extract::language_for_path(path).is_some()
        || path.ends_with(".md")
        || path.ends_with(".sh")
        || path.ends_with(".yml")
        || path.ends_with(".yaml")
        || path.ends_with(".toml")
}

pub fn skipped_path(path: &str) -> bool {
    path.split('/').any(|part| {
        matches!(
            part,
            "target" | "node_modules" | "vendor" | "dist" | ".git" | "tmp"
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_ref_resolves_without_a_second_checkout() {
        let dir = std::env::temp_dir().join(format!("xmesh-ir-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/net.rs"), "pub fn parse_header() {}\n").unwrap();
        let repo = git2::Repository::init(&dir).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("src/net.rs")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let sig = git2::Signature::now("xmesh", "xmesh@localhost").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap();
        let (tree_hex, files) = resolve_tree(&dir, "HEAD").unwrap();
        assert_eq!(tree_hex.len(), 40);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/net.rs");
        let body = read_blobs(&dir, &[hex(&files[0].oid)]);
        assert!(String::from_utf8_lossy(&body[0].1).contains("parse_header"));
        let hits = symbol_search(&dir, "HEAD", "parse_header").unwrap();
        assert!(hits.contains("parse_header"), "{hits}");
        fs::write(dir.join("blob.bin"), b"abc\0def").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("blob.bin")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "bin", &tree, &[&parent])
            .unwrap();
        let shown = read_range(&dir, "HEAD", "blob.bin", 1, 4).unwrap();
        assert_eq!(shown, "binary file, not shown");
        let _ = fs::remove_dir_all(&dir);
    }
}
