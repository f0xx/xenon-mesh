//! DR-80 ephemeral command sandbox.
//!
//! Chat worktrees stay at `git.sandbox_root/<hash>`. This module only
//! creates `git.sandbox_root/exec/<run_id>/` and runs bubblewrap there.
//! An exec run is a `git archive` extract, not a registered `git worktree`.
//! Drop and startup GC delete the run directory. They do not prune chat
//! worktree metadata.

use crate::config::AppConfig;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static RUN_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Default)]
pub struct Capability {
    pub sandbox: bool,
    pub python3: bool,
    pub sh: bool,
}

#[derive(Debug)]
pub struct Outcome {
    pub exit_code: i32,
    pub timed_out: bool,
    pub output: String,
}

pub struct ExecRun {
    pub dir: PathBuf,
    pub work: PathBuf,
    pub target: PathBuf,
}

impl Drop for ExecRun {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn probe() -> Capability {
    if !bwrap_ok() {
        return Capability::default();
    }
    Capability {
        sandbox: true,
        python3: interpreter_ok(python_bin(), &["--version"]),
        sh: interpreter_ok(sh_bin(), &["-c", "true"]),
    }
}

pub fn python_bin() -> &'static str {
    if Path::new("/usr/bin/python3").exists() {
        "/usr/bin/python3"
    } else {
        "/bin/python3"
    }
}

pub fn sh_bin() -> &'static str {
    if Path::new("/usr/bin/sh").exists() {
        "/usr/bin/sh"
    } else {
        "/bin/sh"
    }
}

fn bwrap_ok() -> bool {
    Command::new("bwrap")
        .args([
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--unshare-pid",
            "--unshare-net",
            "/bin/true",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn interpreter_ok(bin: &str, args: &[&str]) -> bool {
    let mut cmd = Command::new("bwrap");
    apply_base_mounts(&mut cmd, None, false);
    cmd.arg(bin).args(args);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn gc_orphans(cfg: &AppConfig) {
    let Ok(root) = crate::sandbox::root(cfg) else {
        return;
    };
    let exec = root.join("exec");
    let Ok(entries) = std::fs::read_dir(&exec) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

pub fn start_run(cfg: &AppConfig) -> Result<ExecRun, String> {
    let root = crate::sandbox::root(cfg)?;
    let run_id = new_run_id();
    let dir = root.join("exec").join(&run_id);
    let work = dir.join("work");
    let target = dir.join("target");
    std::fs::create_dir_all(&work).map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&target).map_err(|err| err.to_string())?;
    Ok(ExecRun { dir, work, target })
}

fn new_run_id() -> String {
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let hash = blake3::hash(format!("{nanos}-{seq}-{}", std::process::id()).as_bytes());
    crate::text::until(&hash.to_hex(), 24).to_string()
}

pub fn checkout_tree(repo: &Path, tree_oid: &str, work: &Path) -> Result<(), String> {
    if tree_oid.trim().is_empty() {
        return Err("no pinned tree for this run".into());
    }
    std::fs::create_dir_all(work).map_err(|err| err.to_string())?;
    let mut archive = git_cmd(repo)
        .args(["archive", "--format=tar", tree_oid.trim()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| err.to_string())?;
    let stdout = archive.stdout.take().ok_or("git archive closed stdout")?;
    let tar = Command::new("tar")
        .args(["-x", "-C"])
        .arg(work)
        .stdin(stdout)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|err| err.to_string())?;
    let archived = archive.wait_with_output().map_err(|err| err.to_string())?;
    if !archived.status.success() {
        return Err(git_err(&archived));
    }
    if !tar.status.success() {
        return Err(String::from_utf8_lossy(&tar.stderr)
            .chars()
            .take(400)
            .collect());
    }
    Ok(())
}

/// Keep a unified diff intact. `trim()` would drop a trailing blank context line.
pub fn patch_body(diff: &str) -> &str {
    if diff.trim().is_empty() {
        ""
    } else {
        diff.trim_matches(|c| c == '\n' || c == '\r')
    }
}

pub fn apply_patch(work: &Path, patch: &str) -> Result<(), String> {
    let patch = patch_body(patch);
    if patch.is_empty() {
        return Ok(());
    }
    let mut owned = patch.to_string();
    if !owned.ends_with('\n') {
        owned.push('\n');
    }
    let aligned = crate::ir::align_diff_in_repo(work, &owned).map_err(|err| err.to_string())?;
    git_apply(work, &aligned, true)?;
    git_apply(work, &aligned, false)
}

fn git_apply(work: &Path, diff: &str, check: bool) -> Result<(), String> {
    let mut args = vec!["apply", "--whitespace=nowarn"];
    if check {
        args.push("--check");
    }
    args.push("-");
    let mut child = crate::git_cmd::at(work)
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

pub fn run_argv(
    run: &ExecRun,
    argv: &[String],
    timeout: Duration,
    max_chars: usize,
    script: Option<&Path>,
    allow_net: bool,
) -> Result<Outcome, String> {
    if argv.is_empty() {
        return Err("sandbox command is empty".into());
    }
    let mut cmd = Command::new("bwrap");
    apply_base_mounts(&mut cmd, Some(run), allow_net);
    if let Some(script) = script {
        cmd.args(["--ro-bind"]);
        cmd.arg(script);
        cmd.arg("/tmp/otsn_script");
    }
    cmd.args(["--chdir", "/work"]);
    cmd.args(argv);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|err| err.to_string())?;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut output = String::new();
                if let Some(mut out) = child.stdout.take() {
                    let mut buf = Vec::new();
                    let _ = std::io::Read::read_to_end(&mut out, &mut buf);
                    output.push_str(&String::from_utf8_lossy(&buf));
                }
                if let Some(mut err) = child.stderr.take() {
                    let mut buf = Vec::new();
                    let _ = std::io::Read::read_to_end(&mut err, &mut buf);
                    if !output.is_empty() && !buf.is_empty() {
                        output.push('\n');
                    }
                    output.push_str(&String::from_utf8_lossy(&buf));
                }
                return Ok(Outcome {
                    exit_code: status.code().unwrap_or(1),
                    timed_out: false,
                    output: truncate_head_tail(&output, max_chars),
                });
            }
            Ok(None) if started.elapsed() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Ok(Outcome {
                    exit_code: 124,
                    timed_out: true,
                    output: "sandbox timeout".into(),
                });
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(err) => return Err(err.to_string()),
        }
    }
}

fn daemon_user_name() -> Option<String> {
    let uid = current_uid()?;
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    passwd.lines().find_map(|line| {
        let mut parts = line.split(':');
        let name = parts.next()?;
        let _ = parts.next()?;
        let id = parts.next()?.parse::<u32>().ok()?;
        (id == uid).then(|| name.to_string())
    })
}

fn stage_passwd(run: &ExecRun) -> Option<PathBuf> {
    let uid = current_uid()?;
    let text = std::fs::read_to_string("/etc/passwd").ok()?;
    let mut out = String::new();
    for line in text.lines() {
        let mut parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 7 && parts[2].parse::<u32>().ok() == Some(uid) {
            parts[5] = "/tmp";
            out.push_str(&parts.join(":"));
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    let dest = run.dir.join("passwd");
    std::fs::write(&dest, out).ok()?;
    Some(dest)
}

fn current_uid() -> Option<u32> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|line| {
        line.strip_prefix("Uid:")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|id| id.parse::<u32>().ok())
    })
}

fn ssh_auth_sock() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let ssh_home = PathBuf::from(&home).join(".ssh");
    let mut candidates = Vec::new();
    if let Ok(sock) = std::env::var("SSH_AUTH_SOCK") {
        candidates.push(PathBuf::from(sock));
    }
    if let Ok(entries) = std::fs::read_dir(ssh_home.join("agent")) {
        for entry in entries.flatten() {
            candidates.push(entry.path());
        }
    }
    for path in candidates {
        if !is_unix_socket(&path) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(&ssh_home) {
            return Some(format!("/tmp/.ssh/{}", rel.display()));
        }
    }
    None
}

fn is_unix_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|meta| {
            use std::os::unix::fs::FileTypeExt;
            meta.file_type().is_socket()
        })
        .unwrap_or(false)
}

fn stage_ssh_client(run: &ExecRun) -> Option<PathBuf> {
    let dest = run.dir.join("ssh");
    std::fs::create_dir_all(dest.join("ssh_config.d")).ok()?;
    let src = Path::new("/etc/ssh/ssh_config");
    if src.is_file() {
        std::fs::copy(src, dest.join("ssh_config")).ok()?;
    }
    if let Ok(entries) = std::fs::read_dir("/etc/ssh/ssh_config.d") {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let name = entry.file_name();
                let _ = std::fs::copy(&path, dest.join("ssh_config.d").join(name));
            }
        }
    }
    let revoked = Path::new("/etc/ssh/ssh_revoked_hosts");
    if revoked.is_file() {
        let _ = std::fs::copy(revoked, dest.join("ssh_revoked_hosts"));
    }
    Some(dest)
}

fn apply_base_mounts(cmd: &mut Command, run: Option<&ExecRun>, allow_net: bool) {
    cmd.args(["--clearenv"]);
    cmd.args(["--setenv", "PATH", "/usr/bin:/bin"]);
    cmd.args(["--setenv", "CARGO_HOME", "/cargo"]);
    cmd.args(["--setenv", "CARGO_TARGET_DIR", "/work/target"]);
    cmd.args(["--setenv", "HOME", "/tmp"]);
    if let Some(user) = daemon_user_name() {
        cmd.args(["--setenv", "USER", &user]);
        cmd.args(["--setenv", "LOGNAME", &user]);
    }
    cmd.args(["--ro-bind", "/usr", "/usr"]);
    cmd.args(["--ro-bind", "/bin", "/bin"]);
    cmd.args(["--ro-bind", "/lib", "/lib"]);
    cmd.args(["--ro-bind-try", "/lib64", "/lib64"]);
    cmd.args(["--tmpfs", "/tmp"]);
    cmd.args(["--proc", "/proc"]);
    cmd.args(["--dev", "/dev"]);
    cmd.args(["--ro-bind-try", "/etc/ssl", "/etc/ssl"]);
    if let Some(run) = run {
        if let Some(passwd) = stage_passwd(run) {
            cmd.arg("--ro-bind").arg(passwd).arg("/etc/passwd");
        } else {
            cmd.args(["--ro-bind-try", "/etc/passwd", "/etc/passwd"]);
        }
    } else {
        cmd.args(["--ro-bind-try", "/etc/passwd", "/etc/passwd"]);
    }
    cmd.args(["--ro-bind-try", "/etc/group", "/etc/group"]);
    cmd.args(["--ro-bind-try", "/etc/nsswitch.conf", "/etc/nsswitch.conf"]);
    if let Ok(home) = std::env::var("HOME") {
        let registry = PathBuf::from(&home).join(".cargo/registry");
        let git = PathBuf::from(&home).join(".cargo/git");
        cmd.arg("--ro-bind-try")
            .arg(registry)
            .arg("/cargo/registry");
        cmd.arg("--ro-bind-try").arg(git).arg("/cargo/git");
        if allow_net {
            let ssh = PathBuf::from(&home).join(".ssh");
            cmd.arg("--ro-bind-try").arg(ssh).arg("/tmp/.ssh");
            if let Some(sock) = ssh_auth_sock() {
                cmd.args(["--setenv", "SSH_AUTH_SOCK", &sock]);
            }
        }
    }
    if allow_net {
        cmd.args(["--ro-bind-try", "/etc/resolv.conf", "/etc/resolv.conf"]);
        cmd.args(["--ro-bind-try", "/etc/hosts", "/etc/hosts"]);
        if let Some(run) = run {
            if let Some(ssh_dir) = stage_ssh_client(run) {
                cmd.arg("--ro-bind").arg(ssh_dir).arg("/etc/ssh");
            }
        }
        cmd.args(["--unshare-pid", "--die-with-parent"]);
    } else {
        cmd.args(["--unshare-net", "--unshare-pid", "--die-with-parent"]);
    }
    if let Some(run) = run {
        cmd.arg("--bind").arg(&run.work).arg("/work");
        cmd.arg("--bind").arg(&run.target).arg("/work/target");
    } else {
        cmd.args(["--tmpfs", "/work"]);
    }
}

pub fn truncate_head_tail(text: &str, max_chars: usize) -> String {
    let max_chars = max_chars.max(1);
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(24).max(2);
    let head_n = keep / 2;
    let tail_n = keep - head_n;
    let head: String = text.chars().take(head_n).collect();
    let tail: String = text
        .chars()
        .rev()
        .take(tail_n)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    format!("{head}\n… truncated …\n{tail}")
}

pub fn list_tree(repo: &Path, tree_oid: &str, prefix: &str) -> Result<String, String> {
    let (_, files) = crate::ir::resolve_tree(repo, tree_oid).map_err(|err| err.to_string())?;
    let prefix = prefix.trim().trim_start_matches("./");
    let mut lines = Vec::new();
    for file in files {
        if !prefix.is_empty()
            && file.path != prefix
            && !file.path.starts_with(&format!("{prefix}/"))
        {
            continue;
        }
        lines.push(file.path);
        if lines.len() >= 200 {
            break;
        }
    }
    if lines.is_empty() {
        Ok("no files in the pinned tree".into())
    } else {
        Ok(lines.join("\n"))
    }
}

pub fn diff_against_patch(
    repo: &Path,
    tree_oid: &str,
    patch: &str,
    path: &str,
) -> Result<String, String> {
    let patch = patch_body(patch);
    if patch.is_empty() {
        return Err("no candidate PATCH in this thread".into());
    }
    let base = std::env::temp_dir().join(format!(
        "xmesh-diff-{}-{}",
        std::process::id(),
        RUN_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let before = base.join("before");
    let after = base.join("after");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&before).map_err(|err| err.to_string())?;
    std::fs::create_dir_all(&after).map_err(|err| err.to_string())?;
    let result = (|| {
        checkout_tree(repo, tree_oid, &before)?;
        checkout_tree(repo, tree_oid, &after)?;
        apply_patch(&after, patch)?;
        let mut diff = Command::new("diff");
        diff.args(["-ruN"]);
        if path.trim().is_empty() {
            diff.arg(&before).arg(&after);
        } else {
            diff.arg(before.join(path.trim()))
                .arg(after.join(path.trim()));
        }
        let output = diff.output().map_err(|err| err.to_string())?;
        let text = String::from_utf8_lossy(&output.stdout).to_string();
        if text.trim().is_empty() {
            Ok(patch.to_string())
        } else {
            Ok(text)
        }
    })();
    let _ = std::fs::remove_dir_all(&base);
    result
}

fn git_cmd(repo: &Path) -> Command {
    // The daemon cwd is `/`. Name the repository on every git call.
    crate::git_cmd::at(repo)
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

pub fn script_ready(query: &str, interpreters: &[String]) -> Result<(String, String), String> {
    let parsed: serde_json::Value = serde_json::from_str(query).unwrap_or_default();
    let interpreter = parsed
        .get("interpreter")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let code = parsed
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if interpreter != "python3" && interpreter != "sh" {
        return Err(format!(
            "run_script interpreter must be python3 or sh. Enabled interpreters: {}",
            interpreters.join(", ")
        ));
    }
    if !interpreters.iter().any(|item| item == &interpreter) {
        return Err(format!(
            "interpreter `{interpreter}` is not available. Enabled interpreters: {}",
            interpreters.join(", ")
        ));
    }
    if code.trim().is_empty() || code.len() > 32_768 {
        return Err("run_script code is empty or longer than 32768 bytes".into());
    }
    Ok((interpreter, code))
}

pub fn write_script(run: &ExecRun, code: &str) -> Result<PathBuf, String> {
    let path = run.dir.join("otsn_script");
    std::fs::write(&path, code).map_err(|err| err.to_string())?;
    Ok(path)
}

pub fn verify_timeout(cfg: &AppConfig) -> Duration {
    Duration::from_secs(cfg.git.verify_timeout_secs.max(1) as u64)
}

pub fn exec_timeout(cfg: &AppConfig) -> Duration {
    Duration::from_secs(cfg.git.exec_timeout_secs.max(1) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_truncation_keeps_utf8_edges() {
        let text = "α".repeat(40);
        let cut = truncate_head_tail(&text, 16);
        assert!(cut.contains("truncated"));
        assert!(cut.starts_with('α'));
        assert!(cut.ends_with('α'));
        assert!(cut.chars().count() < 40);
    }

    #[test]
    fn drop_removes_the_exec_run() {
        let root = std::env::temp_dir().join(format!("xmesh-exec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("exec")).unwrap();
        let dir = root.join("exec").join("run1");
        std::fs::create_dir_all(dir.join("work")).unwrap();
        {
            let run = ExecRun {
                dir: dir.clone(),
                work: dir.join("work"),
                target: dir.join("target"),
            };
            assert!(run.work.is_dir());
        }
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failed_patch_does_not_need_bwrap() {
        let root = std::env::temp_dir().join(format!("xmesh-patch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        let err = apply_patch(&root, "this is not a patch\n").unwrap_err();
        assert!(!err.is_empty());
        std::fs::write(root.join("a.txt"), "one\n\n").unwrap();
        let patch = "\
diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1,2 +1,2 @@
-one
+two
 
";
        apply_patch(&root, patch).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("a.txt")).unwrap(),
            "two\n\n"
        );
        std::fs::write(root.join("b.txt"), "keep\nmid\ntail\n").unwrap();
        let mid = "\
diff --git a/b.txt b/b.txt
--- a/b.txt
+++ b/b.txt
@@ -1,2 +1,3 @@
 keep
 mid
+added
";
        apply_patch(&root, mid).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("b.txt")).unwrap(),
            "keep\nmid\nadded\ntail\n"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_reports_sandbox_when_bwrap_works() {
        let cap = probe();
        if Command::new("bwrap").arg("--version").output().is_err() {
            assert!(!cap.sandbox);
            return;
        }
        if Command::new("bwrap")
            .args([
                "--ro-bind",
                "/usr",
                "/usr",
                "--ro-bind",
                "/bin",
                "/bin",
                "--ro-bind",
                "/lib",
                "/lib",
                "--ro-bind-try",
                "/lib64",
                "/lib64",
                "--unshare-pid",
                "--unshare-net",
                "/bin/true",
            ])
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
        {
            assert!(cap.sandbox);
        }
    }

    #[test]
    fn script_ready_rejects_bad_interpreter_and_size_before_a_run() {
        let interpreters = vec!["sh".into()];
        let missing =
            script_ready(r#"{"interpreter":"","code":"echo hi"}"#, &interpreters).unwrap_err();
        assert!(missing.contains("python3 or sh"));
        let blocked = script_ready(
            r#"{"interpreter":"python3","code":"print(1)"}"#,
            &interpreters,
        )
        .unwrap_err();
        assert!(blocked.contains("not available"));
        let empty = script_ready(r#"{"interpreter":"sh","code":"  "}"#, &interpreters).unwrap_err();
        assert!(empty.contains("empty"));
        let long = "x".repeat(32_769);
        let too_big = script_ready(
            &serde_json::json!({"interpreter":"sh","code": long}).to_string(),
            &interpreters,
        )
        .unwrap_err();
        assert!(too_big.contains("32768"));
        let ok = script_ready(r#"{"interpreter":"sh","code":"echo hi"}"#, &interpreters).unwrap();
        assert_eq!(ok.0, "sh");
    }

    fn tiny_repo(tag: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("xmesh-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.email=test@example", "-c", "user.name=test"])
                .args(args)
                .current_dir(&root)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        std::fs::write(root.join("b.txt"), "keep\n").unwrap();
        git(&["add", "a.txt", "b.txt"]);
        git(&["commit", "-qm", "seed"]);
        root
    }

    #[test]
    fn list_files_and_git_diff_stay_on_the_pinned_tree() {
        let repo = tiny_repo("list");
        let listed = list_tree(&repo, "HEAD", "").unwrap();
        assert!(listed.contains("a.txt"));
        assert!(listed.contains("b.txt"));
        let prefixed = list_tree(&repo, "HEAD", "a.txt").unwrap();
        assert_eq!(prefixed, "a.txt");
        let patch =
            "diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-one\n+two\n";
        let diff = diff_against_patch(&repo, "HEAD", patch, "").unwrap();
        assert!(diff.contains("a.txt"));
        assert!(diff.contains("two"));
        assert!(!diff.contains("xmesh-before"));
        assert!(!diff.contains(".xmesh-before"));
        let _ = std::fs::remove_dir_all(&repo);
    }

    #[test]
    fn sandbox_run_keeps_work_private_and_binds_the_script_after_tmp() {
        let cap = probe();
        if !cap.sandbox {
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("xmesh-bwrap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("exec").join("run1");
        let work = dir.join("work");
        let target = dir.join("target");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        std::fs::write(work.join("hello.txt"), "hello\n").unwrap();
        let run = ExecRun {
            dir: dir.clone(),
            work: work.clone(),
            target,
        };
        let out = run_argv(
            &run,
            &[
                sh_bin().into(),
                "-c".into(),
                "cat hello.txt; test ! -e /root; echo isolated".into(),
            ],
            Duration::from_secs(10),
            12_000,
            None,
            false,
        )
        .unwrap();
        assert_eq!(out.exit_code, 0, "{}", out.output);
        assert!(out.output.contains("hello"));
        assert!(out.output.contains("isolated"));
        if cap.python3 {
            let script = write_script(&run, "print('script-ok')\n").unwrap();
            assert!(!work.join("otsn_script").exists());
            let script_out = run_argv(
                &run,
                &[python_bin().into(), "/tmp/otsn_script".into()],
                Duration::from_secs(10),
                12_000,
                Some(&script),
                false,
            )
            .unwrap();
            assert_eq!(script_out.exit_code, 0, "{}", script_out.output);
            assert!(script_out.output.contains("script-ok"));
        }
        drop(run);
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_sandbox_resolves_the_daemon_user_and_starts_ssh() {
        let cap = probe();
        if !cap.sandbox || !cap.sh {
            return;
        }
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("xmesh-ssh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("exec").join("run1");
        let work = dir.join("work");
        let target = dir.join("target");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&target).unwrap();
        let run = ExecRun {
            dir: dir.clone(),
            work,
            target,
        };
        let out = run_argv(
            &run,
            &[
                sh_bin().into(),
                "-c".into(),
                "getent passwd \"$(id -u)\"; ssh -V; test \"$(getent passwd \"$(id -u)\" | cut -d: -f6)\" = /tmp; test ! -e /etc/ssh/ssh_host_ed25519_key; test ! -e /etc/shadow; if test -f /etc/ssh/ssh_config; then ssh -G invalid.invalid >/dev/null; fi".into(),
            ],
            Duration::from_secs(10),
            12_000,
            None,
            true,
        )
        .unwrap();
        assert_eq!(out.exit_code, 0, "{}", out.output);
        assert!(
            !out.output.contains("No user exists for uid"),
            "{}",
            out.output
        );
        assert!(
            !out.output.contains("Bad owner or permissions"),
            "{}",
            out.output
        );
        drop(run);
        let _ = std::fs::remove_dir_all(&root);
    }
}
