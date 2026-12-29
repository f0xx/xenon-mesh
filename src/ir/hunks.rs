//! Repair unified diffs whose `@@` headers do not match the blob.
//!
//! Small models copy `NNN | ` line numbers into the patch and guess the
//! starting line. The anchor is the context and removal lines. A unique
//! match rewrites the header. More than one match, or none, rejects the hunk.
//!
//! `git apply` treats a hunk with no trailing context as an end-of-file
//! edit, and a hunk with no leading context as a start-of-file edit. After
//! the anchor matches, missing edge context is copied from the file so a
//! mid-file change is not rejected as `patch does not apply`.

use std::fmt::Write as _;
use std::path::Path;

#[derive(Debug)]
pub enum AlignError {
    NoHunksFound,
    EmptyAnchor(usize),
    AnchorNotFound { hunk_idx: usize, hint_line: usize },
    AmbiguousAnchor { hunk_idx: usize, matches: usize },
    MissingFile(String),
}

impl std::fmt::Display for AlignError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoHunksFound => write!(f, "the diff has no hunks to align"),
            Self::EmptyAnchor(idx) => write!(f, "hunk {idx} has no context or removed lines to search for"),
            Self::AnchorNotFound { hunk_idx, hint_line } => write!(
                f,
                "hunk {hunk_idx} does not match the file near line {hint_line}; quote unchanged lines from the slice"
            ),
            Self::AmbiguousAnchor { hunk_idx, matches } => write!(
                f,
                "hunk {hunk_idx} matches {matches} places; add a surrounding line that occurs once"
            ),
            Self::MissingFile(path) => write!(f, "cannot align `{path}`: the file is not in the tree"),
        }
    }
}

#[derive(Debug, Clone)]
enum DiffOp {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Debug)]
struct RawHunk {
    claimed_old_start: usize,
    ops: Vec<DiffOp>,
}

pub fn align_file_diff(
    original_blob: &str,
    raw_diff: &str,
    slice_hints: &[usize],
) -> Result<String, AlignError> {
    let orig_lines: Vec<&str> = original_blob.lines().collect();
    let (headers, hunks) = parse_raw_hunks(raw_diff);
    if hunks.is_empty() {
        return Err(AlignError::NoHunksFound);
    }
    let mut out = String::with_capacity(raw_diff.len() + 64);
    for header in headers {
        let _ = writeln!(out, "{header}");
    }
    let mut found = Vec::with_capacity(hunks.len());
    let mut min_search_idx = 0usize;
    for (hunk_idx, hunk) in hunks.into_iter().enumerate() {
        let anchor: Vec<&str> = hunk
            .ops
            .iter()
            .filter_map(|op| match op {
                DiffOp::Context(s) | DiffOp::Remove(s) => Some(s.as_str()),
                DiffOp::Add(_) => None,
            })
            .collect();
        if anchor.is_empty() {
            return Err(AlignError::EmptyAnchor(hunk_idx));
        }
        let mut hints = Vec::new();
        if hunk.claimed_old_start > 0 {
            hints.push(hunk.claimed_old_start.saturating_sub(1));
        }
        for hint in slice_hints {
            if *hint > 0 {
                hints.push(hint.saturating_sub(1));
            }
        }
        let match_idx = find_anchor_position(&orig_lines, &anchor, min_search_idx, &hints)
            .map_err(|matches| {
                if matches == 0 {
                    AlignError::AnchorNotFound {
                        hunk_idx,
                        hint_line: hunk.claimed_old_start,
                    }
                } else {
                    AlignError::AmbiguousAnchor { hunk_idx, matches }
                }
            })?;
        min_search_idx = match_idx + anchor.len();
        found.push((match_idx, anchor.len(), hunk.ops));
    }
    let mut cumulative_delta: isize = 0;
    let mut pad_floor = 0usize;
    for (idx, (match_idx, anchor_len, ops)) in found.iter().enumerate() {
        let pad_ceil = found
            .get(idx + 1)
            .map(|(next_idx, _, _)| *next_idx)
            .unwrap_or(orig_lines.len());
        let (old_start_idx, ops) = pad_git_context(
            &orig_lines,
            *match_idx,
            *anchor_len,
            ops,
            pad_floor,
            pad_ceil,
        );
        let old_count = ops
            .iter()
            .filter(|op| !matches!(op, DiffOp::Add(_)))
            .count();
        let added = ops.iter().filter(|op| matches!(op, DiffOp::Add(_))).count();
        let removed = ops
            .iter()
            .filter(|op| matches!(op, DiffOp::Remove(_)))
            .count();
        let new_count = old_count - removed + added;
        let old_start = old_start_idx + 1;
        let new_start = (old_start as isize + cumulative_delta).max(1) as usize;
        let _ = writeln!(
            out,
            "@@ -{old_start},{old_count} +{new_start},{new_count} @@"
        );
        for op in &ops {
            match op {
                DiffOp::Context(s) => {
                    let _ = writeln!(out, " {s}");
                }
                DiffOp::Remove(s) => {
                    let _ = writeln!(out, "-{s}");
                }
                DiffOp::Add(s) => {
                    let _ = writeln!(out, "+{s}");
                }
            }
        }
        cumulative_delta += added as isize - removed as isize;
        pad_floor = old_start_idx + old_count;
    }
    if original_blob.ends_with('\n') && !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// Align every file section against the worktree. A new file (`/dev/null`)
/// is left untouched. A diff with no hunks is returned as it arrived.
pub fn align_diff_in_repo(repo: &Path, raw_diff: &str) -> Result<String, AlignError> {
    if !raw_diff.contains("@@") {
        return Ok(raw_diff.to_string());
    }
    let sections = split_files(raw_diff);
    if sections.is_empty() {
        return align_file_diff("", raw_diff, &[]);
    }
    let mut out = String::new();
    for (path, old_is_null, body) in sections {
        if old_is_null {
            out.push_str(&body);
            if !body.ends_with('\n') {
                out.push('\n');
            }
            continue;
        }
        let Some(path) = path else {
            let aligned = align_file_diff("", &body, &[])?;
            out.push_str(&aligned);
            continue;
        };
        let full = repo.join(&path);
        let bytes = std::fs::read(&full).map_err(|_| AlignError::MissingFile(path.clone()))?;
        let text = String::from_utf8_lossy(&bytes);
        let aligned = align_file_diff(&text, &body, &[])?;
        out.push_str(&aligned);
        if !aligned.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

fn split_files(raw: &str) -> Vec<(Option<String>, bool, String)> {
    let mut sections = Vec::new();
    let mut current_path = None;
    let mut old_is_null = false;
    let mut buf = String::new();
    let mut started = false;
    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            if started {
                sections.push((current_path.take(), old_is_null, std::mem::take(&mut buf)));
            }
            started = true;
            current_path = path_from_git_header(line);
            old_is_null = false;
        }
        if line.starts_with("--- ") {
            old_is_null = line.contains("/dev/null");
            if current_path.is_none() {
                current_path = path_from_minus(line);
            }
        }
        buf.push_str(line);
        buf.push('\n');
    }
    if started || !buf.is_empty() {
        sections.push((current_path, old_is_null, buf));
    }
    sections
}

fn path_from_git_header(line: &str) -> Option<String> {
    let mut parts = line.split_whitespace();
    let _ = parts.next();
    let _ = parts.next();
    let a = parts.next()?;
    Some(a.trim_start_matches("a/").to_string())
}

fn path_from_minus(line: &str) -> Option<String> {
    let rest = line.trim_start_matches("--- ").trim();
    let path = rest.split_whitespace().next()?;
    if path == "/dev/null" {
        return None;
    }
    Some(path.trim_start_matches("a/").to_string())
}

fn find_anchor_position(
    orig_lines: &[&str],
    anchor: &[&str],
    min_idx: usize,
    hints: &[usize],
) -> Result<usize, usize> {
    if anchor.is_empty() || anchor.len() > orig_lines.len() || min_idx >= orig_lines.len() {
        return Err(0);
    }
    for &hint in hints {
        let start = hint.saturating_sub(45).max(min_idx);
        let end = (hint + 45).min(orig_lines.len().saturating_sub(anchor.len()));
        if start <= end {
            let hits = scan_range(orig_lines, anchor, start, end, false);
            if hits.len() == 1 {
                return Ok(hits[0]);
            }
        }
    }
    let max_start = orig_lines.len() - anchor.len();
    let exact = scan_range(orig_lines, anchor, min_idx, max_start, false);
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        return Err(exact.len());
    }
    let trimmed = scan_range(orig_lines, anchor, min_idx, max_start, true);
    if trimmed.len() == 1 {
        return Ok(trimmed[0]);
    }
    Err(trimmed.len())
}

fn scan_range(
    orig_lines: &[&str],
    anchor: &[&str],
    start: usize,
    end: usize,
    trim_trailing: bool,
) -> Vec<usize> {
    let mut matches = Vec::new();
    if end < start || anchor.is_empty() {
        return matches;
    }
    for i in start..=end {
        let window = &orig_lines[i..i + anchor.len()];
        let hit = if trim_trailing {
            window
                .iter()
                .zip(anchor.iter())
                .all(|(a, b)| a.trim_end() == b.trim_end())
        } else {
            window == anchor
        };
        if hit {
            matches.push(i);
        }
    }
    matches
}

fn parse_raw_hunks(raw_diff: &str) -> (Vec<String>, Vec<RawHunk>) {
    let mut headers = Vec::new();
    let mut hunks = Vec::new();
    let mut current: Option<RawHunk> = None;
    for line in raw_diff.lines() {
        if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("diff --git") {
            if current.is_none() {
                headers.push(line.to_string());
            }
            continue;
        }
        if line.starts_with("@@") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            current = Some(RawHunk {
                claimed_old_start: parse_hunk_old_start(line).unwrap_or(0),
                ops: Vec::new(),
            });
            continue;
        }
        if let Some(hunk) = current.as_mut() {
            if line.starts_with("\\ No newline") {
                continue;
            }
            if let Some(rest) = line.strip_prefix('+') {
                hunk.ops.push(DiffOp::Add(strip_line_number_artifact(rest)));
            } else if let Some(rest) = line.strip_prefix('-') {
                hunk.ops
                    .push(DiffOp::Remove(strip_line_number_artifact(rest)));
            } else if let Some(rest) = line.strip_prefix(' ') {
                hunk.ops
                    .push(DiffOp::Context(strip_line_number_artifact(rest)));
            } else if line.is_empty() {
                hunk.ops.push(DiffOp::Context(String::new()));
            }
        }
    }
    if let Some(hunk) = current {
        hunks.push(hunk);
    }
    (headers, hunks)
}

fn parse_hunk_old_start(header: &str) -> Option<usize> {
    let minus = header.split('-').nth(1)?;
    let num = minus.split(|c: char| !c.is_ascii_digit()).next()?;
    num.parse().ok()
}

/// Copy up to three file lines onto a hunk edge that `git apply` would
/// otherwise treat as the start or end of the file.
fn pad_git_context(
    orig_lines: &[&str],
    match_idx: usize,
    anchor_len: usize,
    ops: &[DiffOp],
    floor: usize,
    ceil: usize,
) -> (usize, Vec<DiffOp>) {
    const PAD: usize = 3;
    let mut start = match_idx;
    let end = match_idx + anchor_len;
    let mut padded = ops.to_vec();
    if !matches!(padded.first(), Some(DiffOp::Context(_))) {
        let pad_from = start.saturating_sub(PAD).max(floor);
        if pad_from < start {
            let mut prefix = orig_lines[pad_from..start]
                .iter()
                .map(|line| DiffOp::Context((*line).to_string()))
                .collect::<Vec<_>>();
            prefix.append(&mut padded);
            padded = prefix;
            start = pad_from;
        }
    }
    if !matches!(padded.last(), Some(DiffOp::Context(_))) {
        let pad_to = (end + PAD).min(ceil).min(orig_lines.len());
        if end < pad_to {
            padded.extend(
                orig_lines[end..pad_to]
                    .iter()
                    .map(|line| DiffOp::Context((*line).to_string())),
            );
        }
    }
    (start, padded)
}

fn strip_line_number_artifact(line: &str) -> String {
    let trimmed = line.trim_start();
    if let Some((num, code)) = trimmed.split_once(" | ") {
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return code.to_string();
        }
    }
    line.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wrong_header_and_a_copied_line_number_are_rewritten() {
        let mut original = String::new();
        for n in 1..=30 {
            original.push_str(&format!("line {n} stays\n"));
        }
        let diff = "\
--- a/src/demo.rs
+++ b/src/demo.rs
@@ -1,3 +1,4 @@
   10 | line 10 stays
 line 11 stays
+let added = 1;
 line 12 stays
";
        let aligned = align_file_diff(&original, diff, &[10]).unwrap();
        assert!(aligned.contains("@@ -10,3 +10,4 @@"), "{aligned}");
        assert!(!aligned.contains(" | "));
        assert!(aligned.contains("+let added = 1;"));
    }

    #[test]
    fn a_mid_file_insert_gains_trailing_context_for_git_apply() {
        let original = "\
from typing import Any

import aiosqlite

logger = logging.getLogger(__name__)
";
        let diff = "\
diff --git a/pipeline.py b/pipeline.py
--- a/pipeline.py
+++ b/pipeline.py
@@ -1,3 +1,4 @@
 from typing import Any
 
 import aiosqlite
+from crawler import RawItem
";
        let aligned = align_file_diff(original, diff, &[]).unwrap();
        assert!(
            aligned
                .contains("+from crawler import RawItem\n \n logger = logging.getLogger(__name__)"),
            "{aligned}"
        );
        assert!(aligned.contains("@@ -1,5 +1,6 @@"), "{aligned}");
    }

    #[test]
    fn an_end_of_file_insert_keeps_the_hunk_at_the_last_line() {
        let original = "alpha\nbeta\n";
        let diff = "\
--- a/f.txt
+++ b/f.txt
@@ -2,1 +2,2 @@
 beta
+gamma
";
        let aligned = align_file_diff(original, diff, &[]).unwrap();
        assert!(aligned.contains("@@ -2,1 +2,2 @@"), "{aligned}");
        assert!(aligned.ends_with("+gamma\n"), "{aligned}");
        assert!(!aligned.contains(" gamma"), "{aligned}");
    }

    #[test]
    fn two_copies_of_the_anchor_are_rejected() {
        let original = "same\nsame\n";
        let diff = "@@ -1,1 +1,1 @@\n-same\n+other\n";
        let err = align_file_diff(original, diff, &[]).unwrap_err();
        assert!(matches!(err, AlignError::AmbiguousAnchor { .. }));
    }
}
