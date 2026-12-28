//! Git process helpers.
//!
//! The daemon often runs as a different user from the repository owner.
//! Each command names the repository and passes that path as `safe.directory`
//! so Git does not stop on the CVE-2022-24765 ownership check.

use std::path::Path;
use std::process::Command;

pub fn safe_directory_arg(path: &Path) -> String {
    format!("safe.directory={}", path.display())
}

pub fn trust(cmd: &mut Command, path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    cmd.arg("-c").arg(safe_directory_arg(path));
}

pub fn trust_tokio(cmd: &mut tokio::process::Command, path: &Path) {
    if path.as_os_str().is_empty() {
        return;
    }
    cmd.arg("-c").arg(safe_directory_arg(path));
}

/// `git -c safe.directory=<path> -C <path>`
pub fn at(path: &Path) -> Command {
    let mut cmd = Command::new("git");
    trust(&mut cmd, path);
    cmd.arg("-C").arg(path);
    cmd
}

/// `git -c safe.directory=<path> --git-dir <path>`
pub fn git_dir(path: &Path) -> Command {
    let mut cmd = Command::new("git");
    trust(&mut cmd, path);
    cmd.arg("--git-dir").arg(path);
    cmd
}

/// Trust both the main repository and a linked worktree, then operate in the worktree.
pub fn at_worktree(repo: &Path, dest: &Path) -> Command {
    let mut cmd = Command::new("git");
    trust(&mut cmd, repo);
    if dest != repo {
        trust(&mut cmd, dest);
    }
    cmd.arg("-C").arg(dest);
    cmd
}

pub fn tokio_at(path: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    trust_tokio(&mut cmd, path);
    cmd.arg("-C").arg(path);
    cmd
}

/// A clone reads `source`. The destination does not exist yet.
pub fn clone_from(source: &Path) -> Command {
    let mut cmd = Command::new("git");
    trust(&mut cmd, source);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn safe_directory_names_the_repository_path() {
        let path = PathBuf::from("/mnt/projects/example");
        assert_eq!(
            safe_directory_arg(&path),
            "safe.directory=/mnt/projects/example"
        );
    }

    #[test]
    fn at_runs_inside_the_named_repository() {
        let root = std::env::temp_dir().join(format!("xmesh-gitcmd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let init = at(&root).args(["init", "-q"]).output().unwrap();
        assert!(
            init.status.success(),
            "{}",
            String::from_utf8_lossy(&init.stderr)
        );
        let inside = at(&root)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .unwrap();
        assert!(inside.status.success());
        assert_eq!(String::from_utf8_lossy(&inside.stdout).trim(), "true");
        let _ = std::fs::remove_dir_all(&root);
    }
}
