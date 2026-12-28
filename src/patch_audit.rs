//! DR-84 second-pair-of-eyes patch audit for a code-channel roles graph.
//!
//! A matching graph suppresses channel auto-apply. A later seat audits the
//! rolling candidate. `PATCH_APPROVE` commits onto an `agent/` or `feature/`
//! side branch. Human Approve and human Merge stay separate.

use crate::roles::Rolling;
use std::path::Path;

pub const CANDIDATE_CAP: usize = 12_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchVerdict {
    Approve,
    Reject,
}

#[derive(Clone, Debug, Default)]
pub struct Live {
    pub active: bool,
    pub candidate: String,
}

pub fn live_key(channel: &str, thread: &str) -> String {
    format!("{channel}\n{thread}")
}

/// Code-channel roles graph with at least two distinct seats.
pub fn active(channel: &str, seats: usize) -> bool {
    seats >= 2 && crate::roles::channel_mode(channel) == crate::roles::ChannelMode::Code
}

pub fn side_branch(name: &str) -> bool {
    let name = name.trim();
    name.starts_with("agent/") || name.starts_with("feature/")
}

pub fn agent_branch(channel: &str, thread: &str) -> String {
    let safe_ch: String = channel
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let safe_th: String = thread
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("agent/{safe_ch}-{safe_th}")
}

pub fn parse_patch_verdict(text: &str) -> Option<(PatchVerdict, String)> {
    let mut found = None;
    for line in text.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        if let Some(rest) = upper.strip_prefix("PATCH_APPROVE") {
            if rest.is_empty() || rest.starts_with(':') || rest.starts_with(' ') {
                let reason = trimmed
                    .get("PATCH_APPROVE".len()..)
                    .unwrap_or("")
                    .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
                    .chars()
                    .take(240)
                    .collect();
                found = Some((PatchVerdict::Approve, reason));
            }
        } else if let Some(rest) = upper.strip_prefix("PATCH_REJECT") {
            if rest.is_empty() || rest.starts_with(':') || rest.starts_with(' ') {
                let reason = trimmed
                    .get("PATCH_REJECT".len()..)
                    .unwrap_or("")
                    .trim_start_matches(|c: char| c == ':' || c.is_whitespace())
                    .chars()
                    .take(240)
                    .collect();
                found = Some((PatchVerdict::Reject, reason));
            }
        }
    }
    found
}

pub fn eligible_auditor(rolling: &Rolling, seat: &str) -> bool {
    !rolling.candidate.trim().is_empty()
        && !rolling.candidate_author_seat.is_empty()
        && rolling.candidate_author_seat != seat
}

pub fn audit_block(rolling: &Rolling, check_summary: &str, eligible: bool) -> String {
    if rolling.candidate.trim().is_empty() && rolling.apply_failed.trim().is_empty() {
        return String::new();
    }
    let mut text = String::from("\n\n[DR-84 AUDIT]\n");
    text.push_str(
        "Repository rules from the frozen system text still apply. Do not ask for those files again.\n",
    );
    if !rolling.candidate.trim().is_empty() {
        text.push_str("Pending candidate");
        if !rolling.candidate_author_seat.is_empty() {
            text.push_str(" from ");
            text.push_str(&rolling.candidate_author_seat);
        }
        text.push_str(":\n```diff\n");
        text.push_str(
            &rolling
                .candidate
                .chars()
                .take(CANDIDATE_CAP)
                .collect::<String>(),
        );
        text.push_str("\n```\n");
    }
    if !check_summary.trim().is_empty() {
        text.push_str("Pre-audit check:\n");
        text.push_str(check_summary.trim());
        text.push('\n');
    }
    if !rolling.apply_failed.trim().is_empty() {
        text.push_str("Last apply_failed:\n");
        text.push_str(rolling.apply_failed.trim());
        text.push('\n');
    }
    if eligible {
        text.push_str(
            "Audit this candidate. Emit `PATCH_APPROVE: <rationale>` or `PATCH_REJECT: <blocker>`. \
             A missing marker is PATCH_REJECT. Do not emit PATCH_APPROVE for your own candidate. \
             `### VERDICT` stays the graph verdict.\n",
        );
    }
    text
}

pub fn clear_candidate(rolling: &mut Rolling) {
    rolling.candidate.clear();
    rolling.candidate_author.clear();
    rolling.candidate_author_seat.clear();
    rolling.candidate_turn_id.clear();
    rolling.apply_failed.clear();
}

pub fn accept_candidate(
    rolling: &mut Rolling,
    author: &str,
    seat: &str,
    turn_id: &str,
    patch: &str,
) {
    let patch = crate::exec_sandbox::patch_body(patch);
    if patch.is_empty() {
        return;
    }
    if !rolling.candidate.is_empty() && rolling.candidate != patch {
        rolling.note(format!("- [{author}] previous patch superseded"));
    }
    rolling.candidate = patch.to_string();
    rolling.candidate_author = author.to_string();
    rolling.candidate_author_seat = seat.to_string();
    rolling.candidate_turn_id = turn_id.to_string();
    rolling.apply_failed.clear();
    rolling.consensus = false;
}

/// Apply an approved candidate onto the target side branch.
pub fn commit_approved(
    sandbox_root: &Path,
    repo: &Path,
    channel: &str,
    thread: &str,
    current: &str,
    diff: &str,
    auditor_seat: &str,
) -> Result<(String, String), String> {
    let forked = !side_branch(current);
    let target = if forked {
        agent_branch(channel, thread)
    } else {
        current.trim().to_string()
    };
    if target.is_empty() || !crate::browse::branch_name_ok(&target) {
        return Err("branch name is not usable".into());
    }
    if forked {
        crate::sandbox::create_branch(repo, &target, "HEAD")?;
    }
    let dest = crate::sandbox::worktree_dir(sandbox_root, channel, thread);
    let applied = crate::sandbox::apply_reviewed(repo, &target, &dest, diff, auditor_seat);
    if applied.is_err() && forked {
        let restore = if current.trim().is_empty() {
            "HEAD"
        } else {
            current.trim()
        };
        if restore != "HEAD" {
            let _ = crate::sandbox::ensure_attached(repo, restore, &dest);
        }
    }
    applied.map(|summary| (target, summary))
}

pub async fn preaudit_check(
    sandbox_root: &Path,
    repo: &Path,
    git_ref: &str,
    patch: &str,
    verify: &[String],
) -> String {
    if verify.is_empty() || patch.trim().is_empty() {
        return String::new();
    }
    let Some(tree) = crate::ir::tree_oid(repo, git_ref) else {
        return "pre-audit check skipped: target tree is unavailable".into();
    };
    let root = sandbox_root.to_path_buf();
    let work = root.join("exec").join(format!(
        "dr84-{}",
        blake3::hash(format!("{git_ref}\n{patch}").as_bytes())
            .to_hex()
            .chars()
            .take(16)
            .collect::<String>()
    ));
    let _ = std::fs::remove_dir_all(&work);
    if let Err(err) = std::fs::create_dir_all(&work) {
        return format!("pre-audit check skipped: {err}");
    }
    let outcome = run_preaudit(repo, &tree, patch, &work, verify).await;
    let _ = std::fs::remove_dir_all(&work);
    outcome
}

async fn run_preaudit(
    repo: &Path,
    tree: &str,
    patch: &str,
    work: &Path,
    verify: &[String],
) -> String {
    if let Err(err) = crate::exec_sandbox::checkout_tree(repo, tree, work) {
        return format!("pre-audit extract failed: {err}");
    }
    if let Err(err) = crate::exec_sandbox::apply_patch(work, patch) {
        return format!("pre-audit apply failed: {err}");
    }
    match crate::executor::verify_workdir(work, verify).await {
        Ok(out) if out.verified => "pre-audit check passed".into(),
        Ok(out) => format!(
            "pre-audit check failed:\n{}",
            out.feedback.chars().take(2_000).collect::<String>()
        ),
        Err(err) => format!("pre-audit check failed: {err}"),
    }
}

pub fn target_ref(current: &str) -> String {
    let current = current.trim();
    if current.is_empty() || current == "HEAD" {
        "HEAD".into()
    } else {
        current.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::roles::Rolling;
    use std::path::PathBuf;

    #[test]
    fn activation_needs_code_graph_with_two_seats() {
        assert!(active("xenon-mesh", 2));
        assert!(!active("xenon-mesh", 1));
        assert!(!active("free", 3));
        assert!(!active("free/lab", 3));
    }

    #[test]
    fn only_agent_and_feature_are_direct_targets() {
        assert!(side_branch("agent/xenon-mesh-m1"));
        assert!(side_branch("feature/audit"));
        assert!(!side_branch("master"));
        assert!(!side_branch("main"));
        assert!(!side_branch("release"));
        assert!(!side_branch("staging"));
        assert!(!side_branch("develop"));
        assert!(!side_branch("HEAD"));
        assert!(!side_branch(""));
    }

    #[test]
    fn parse_last_patch_marker() {
        let text = "PATCH_REJECT: early\nnotes\nPATCH_APPROVE: looks confined\n";
        let (verdict, reason) = parse_patch_verdict(text).expect("marker");
        assert_eq!(verdict, PatchVerdict::Approve);
        assert!(reason.contains("looks confined"));
        assert!(parse_patch_verdict("### VERDICT\nCONSENSUS\n").is_none());
    }

    #[test]
    fn author_is_not_an_auditor() {
        let mut rolling = Rolling::new("q");
        accept_candidate(
            &mut rolling,
            "coder-model",
            "coder",
            "1:coder:4",
            "diff --git a/a b/a\n",
        );
        assert!(!eligible_auditor(&rolling, "coder"));
        assert!(eligible_auditor(&rolling, "reviewer"));
    }

    #[test]
    fn audit_block_points_at_frozen_rules_and_caps_the_diff() {
        let mut rolling = Rolling::new("q");
        let patch = "x".repeat(13_000);
        accept_candidate(&mut rolling, "m", "coder", "t1", &patch);
        rolling.apply_failed = "hunk failed".into();
        let block = audit_block(&rolling, "pre-audit check passed", true);
        assert!(block.contains("frozen system text"));
        assert!(block.contains("PATCH_APPROVE"));
        assert!(block.contains("hunk failed"));
        assert!(!block.contains(&"x".repeat(12_001)));
    }

    #[test]
    fn reviewed_commit_lands_on_agent_branch_with_trailer() {
        let tmp = disk_tmp("dr84");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-b", "master"]);
        std::fs::write(repo.join("readme.txt"), "one\n").unwrap();
        git_ok(&repo, &["add", "readme.txt"]);
        git_ok(
            &repo,
            &[
                "-c",
                "user.name=xmeshd",
                "-c",
                "user.email=xmeshd@localhost",
                "commit",
                "-m",
                "seed",
            ],
        );
        let sandboxes = tmp.join("sandboxes");
        std::fs::create_dir_all(&sandboxes).unwrap();
        let diff = "\
diff --git a/readme.txt b/readme.txt
--- a/readme.txt
+++ b/readme.txt
@@ -1 +1 @@
-one
+two
";
        let (branch, summary) =
            commit_approved(&sandboxes, &repo, "lab", "m1", "master", diff, "reviewer")
                .expect("commit");
        assert_eq!(branch, "agent/lab-m1");
        assert!(summary.contains("agent/lab-m1"));
        let log = git_out(&repo, &["log", "-1", "--format=%B", &branch]);
        assert!(log.contains("Reviewed-by: reviewer"));
        let master = git_out(&repo, &["show", "master:readme.txt"]);
        assert_eq!(master.trim(), "one");
        let side = git_out(&repo, &["show", &format!("{branch}:readme.txt")]);
        assert_eq!(side.trim(), "two");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn failed_apply_does_not_commit() {
        let tmp = disk_tmp("dr84-fail");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let repo = tmp.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_ok(&repo, &["init", "-b", "master"]);
        std::fs::write(repo.join("readme.txt"), "one\n").unwrap();
        git_ok(&repo, &["add", "readme.txt"]);
        git_ok(
            &repo,
            &[
                "-c",
                "user.name=xmeshd",
                "-c",
                "user.email=xmeshd@localhost",
                "commit",
                "-m",
                "seed",
            ],
        );
        let sandboxes = tmp.join("sandboxes");
        std::fs::create_dir_all(&sandboxes).unwrap();
        git_ok(&repo, &["branch", "feature/keep"]);
        let err = commit_approved(
            &sandboxes,
            &repo,
            "lab",
            "m1",
            "feature/keep",
            "not a diff",
            "reviewer",
        )
        .expect_err("bad diff");
        assert!(!err.is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    fn disk_tmp(tag: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("{tag}-{}", std::process::id()))
    }

    fn git_ok(repo: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    fn git_out(repo: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }
}
