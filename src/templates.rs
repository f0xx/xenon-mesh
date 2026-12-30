//! Prompt templates. Compiled-in copies come from `patterns/`. A file of the
//! same name under the configured roles or patterns directory replaces that
//! copy. A UI prompt, when present, wins over both.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

const CODER_MD: &str = include_str!("../patterns/coder.md");
const REVIEWER_MD: &str = include_str!("../patterns/reviewer.md");
const ARCHITECT_MD: &str = include_str!("../patterns/architect.md");
const ASSISTANT_MD: &str = include_str!("../patterns/assistant.md");
const HUB_MD: &str = include_str!("../patterns/hub.md");
const CODER_J2: &str = include_str!("../patterns/coder.j2");
const ARCHITECT_J2: &str = include_str!("../patterns/architect.j2");
const REVIEWER_J2: &str = include_str!("../patterns/reviewer.j2");
const ASSISTANT_J2: &str = include_str!("../patterns/assistant.j2");
const CODING_MD: &str = include_str!("../patterns/coding.md");
const TOOLS_MD: &str = include_str!("../patterns/tools.md");
const SEAT_MD: &str = include_str!("../patterns/seat.md");
const AUDIT_MD: &str = include_str!("../patterns/audit.md");
const AUDIT_ELIGIBLE_MD: &str = include_str!("../patterns/audit-eligible.md");

const ROLE_FILES: &[(&str, &str)] = &[
    ("coder.md", CODER_MD),
    ("reviewer.md", REVIEWER_MD),
    ("architect.md", ARCHITECT_MD),
    ("assistant.md", ASSISTANT_MD),
    ("hub.md", HUB_MD),
    ("coding.md", CODING_MD),
    ("tools.md", TOOLS_MD),
    ("seat.md", SEAT_MD),
    ("audit.md", AUDIT_MD),
    ("audit-eligible.md", AUDIT_ELIGIBLE_MD),
];

const PATTERN_FILES: &[(&str, &str)] = &[
    ("coder.j2", CODER_J2),
    ("architect.j2", ARCHITECT_J2),
    ("reviewer.j2", REVIEWER_J2),
    ("assistant.j2", ASSISTANT_J2),
];

#[derive(Clone, Debug)]
struct TemplateDirs {
    roles: PathBuf,
    patterns: PathBuf,
}

impl TemplateDirs {
    fn defaults() -> Self {
        Self {
            roles: PathBuf::from("/etc/xmeshd/roles"),
            patterns: PathBuf::from("/etc/xmeshd/patterns"),
        }
    }
}

static DIRS: RwLock<TemplateDirs> = RwLock::new(TemplateDirs {
    roles: PathBuf::new(),
    patterns: PathBuf::new(),
});

fn dirs() -> TemplateDirs {
    let guard = DIRS.read().unwrap_or_else(|err| err.into_inner());
    if guard.roles.as_os_str().is_empty() {
        TemplateDirs::defaults()
    } else {
        guard.clone()
    }
}

/// Point later loads at these directories. Empty paths keep the defaults.
pub fn configure(roles_dir: &str, patterns_dir: &str) {
    let mut next = TemplateDirs::defaults();
    if !roles_dir.trim().is_empty() {
        next.roles = PathBuf::from(roles_dir.trim());
    }
    if !patterns_dir.trim().is_empty() {
        next.patterns = PathBuf::from(patterns_dir.trim());
    }
    let mut guard = DIRS.write().unwrap_or_else(|err| err.into_inner());
    *guard = next;
}

pub fn roles_dir() -> PathBuf {
    dirs().roles
}

pub fn patterns_dir() -> PathBuf {
    dirs().patterns
}

/// Copy compiled-in templates into the live directories. A missing file is
/// written. An existing file is left alone unless it still matches the last
/// shipped copy and the binary now carries a newer one.
pub fn install_defaults() -> std::io::Result<()> {
    let dirs = dirs();
    install_set(&dirs.roles, ROLE_FILES)?;
    install_set(&dirs.patterns, PATTERN_FILES)?;
    Ok(())
}

fn install_set(dir: &Path, files: &[(&str, &str)]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let stamp_path = dir.join(".shipped.json");
    let mut stamp = read_stamp(&stamp_path);
    for (name, shipped) in files {
        let dest = dir.join(name);
        let shipped_hash = hash_text(shipped);
        if !dest.exists() {
            std::fs::write(&dest, shipped)?;
            stamp.insert((*name).to_string(), shipped_hash);
            continue;
        }
        let current = std::fs::read_to_string(&dest).unwrap_or_default();
        let current_hash = hash_text(&current);
        if current_hash == shipped_hash {
            stamp.insert((*name).to_string(), shipped_hash);
            continue;
        }
        if stamp.get(*name).is_some_and(|prev| prev == &current_hash) {
            std::fs::write(&dest, shipped)?;
            stamp.insert((*name).to_string(), shipped_hash);
        }
    }
    write_stamp(&stamp_path, &stamp)?;
    Ok(())
}

fn read_stamp(path: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_stamp(path: &Path, stamp: &BTreeMap<String, String>) -> std::io::Result<()> {
    let raw = serde_json::to_string_pretty(stamp).unwrap_or_else(|_| "{}".into());
    std::fs::write(path, raw)
}

fn hash_text(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn read_first(paths: &[PathBuf]) -> Option<String> {
    for path in paths {
        if let Ok(text) = std::fs::read_to_string(path) {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    None
}

fn compiled_role(role: &str) -> &'static str {
    match role {
        "architect" | "supervisor" => ARCHITECT_MD,
        "reviewer" | "critic" | "analyst" => REVIEWER_MD,
        "assistant" => ASSISTANT_MD,
        "hub" => HUB_MD,
        _ => CODER_MD,
    }
}

fn compiled_j2(role: &str) -> &'static str {
    match role {
        "architect" | "supervisor" => ARCHITECT_J2,
        "reviewer" | "critic" | "analyst" => REVIEWER_J2,
        "assistant" => ASSISTANT_J2,
        _ => CODER_J2,
    }
}

fn family_of(model_id: &str) -> String {
    model_id
        .split(['/', ':'])
        .find(|part| !part.is_empty() && *part != "latest")
        .unwrap_or(model_id)
        .replace('/', "_")
}

/// Role wording for a debate seat. UI text wins when it is non-empty.
pub fn role_md(role: &str, ui_override: &str) -> String {
    if !ui_override.trim().is_empty() {
        return ui_override.trim().to_string();
    }
    let dirs = dirs();
    let names = match role {
        "architect" | "supervisor" => ["architect.md", "supervisor.md"],
        "reviewer" | "critic" | "analyst" => ["reviewer.md", "critic.md"],
        "assistant" => ["assistant.md", "assistant.md"],
        "hub" => ["hub.md", "hub.md"],
        _ => ["coder.md", "patcher.md"],
    };
    let mut paths = Vec::new();
    for name in names {
        paths.push(dirs.roles.join(name));
        paths.push(dirs.patterns.join(name));
    }
    read_first(&paths).unwrap_or_else(|| compiled_role(role).to_string())
}

pub fn coding(channel: &str) -> String {
    named("coding.md", CODING_MD).replace("{channel}", channel)
}

pub fn tools() -> String {
    named("tools.md", TOOLS_MD)
}

pub fn seat(role: &str, body: &str) -> String {
    named("seat.md", SEAT_MD)
        .replace("{role}", role)
        .replace("{body}", body)
}

pub fn audit_header() -> String {
    named("audit.md", AUDIT_MD)
}

pub fn audit_eligible() -> String {
    named("audit-eligible.md", AUDIT_ELIGIBLE_MD)
}

pub fn ir_template(role: &str, model_id: &str) -> String {
    let dirs = dirs();
    let family = family_of(model_id);
    let specific = format!("{family}_{role}.j2");
    let role_file = format!("{role}.j2");
    let paths = [
        dirs.patterns.join(&specific),
        dirs.roles.join(&specific),
        dirs.patterns.join(&role_file),
        dirs.roles.join(&role_file),
    ];
    read_first(&paths).unwrap_or_else(|| compiled_j2(role).to_string())
}

fn named(file: &str, compiled: &str) -> String {
    let dirs = dirs();
    read_first(&[dirs.roles.join(file), dirs.patterns.join(file)])
        .unwrap_or_else(|| compiled.to_string())
}

/// A chat with no repository, or a `free` / `free/…` channel, is free-style.
pub fn freestyle_chat(channel: &str, has_repo: bool) -> bool {
    crate::quarantine::skips_repo_context(channel) || !has_repo
}

/// Role templates belong to a roles graph, or to a debate on a repository
/// channel. A free-style debate keeps the operator prompt and does not load
/// compiled reviewer or architect wording.
pub fn wants_role_templates(debate: bool, roles_graph: bool, freestyle: bool) -> bool {
    roles_graph || (debate && !freestyle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dirs() -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "xmeshd-templates-{}-{}",
            std::process::id(),
            blake3::hash(format!("{:?}", std::time::Instant::now()).as_bytes())
                .to_hex()
                .chars()
                .take(12)
                .collect::<String>()
        ));
        (root.clone(), root.join("roles"), root.join("patterns"))
    }

    fn load_role(dirs: &TemplateDirs, role: &str, ui_override: &str) -> String {
        if !ui_override.trim().is_empty() {
            return ui_override.trim().to_string();
        }
        let names = match role {
            "architect" | "supervisor" => ["architect.md", "supervisor.md"],
            "reviewer" | "critic" | "analyst" => ["reviewer.md", "critic.md"],
            "assistant" => ["assistant.md", "assistant.md"],
            "hub" => ["hub.md", "hub.md"],
            _ => ["coder.md", "patcher.md"],
        };
        let mut paths = Vec::new();
        for name in names {
            paths.push(dirs.roles.join(name));
            paths.push(dirs.patterns.join(name));
        }
        read_first(&paths).unwrap_or_else(|| compiled_role(role).to_string())
    }

    #[test]
    fn compiled_role_text_is_used_when_no_file_is_installed() {
        let (root, roles, patterns) = temp_dirs();
        let dirs = TemplateDirs { roles, patterns };
        let text = load_role(&dirs, "coder", "");
        assert!(text.contains("You are a lead engineer"));
        assert_eq!(load_role(&dirs, "coder", "custom seat"), "custom seat");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_roles_file_replaces_the_compiled_copy() {
        let (root, roles, patterns) = temp_dirs();
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("coder.md"), "edited coder").unwrap();
        let dirs = TemplateDirs {
            roles: roles.clone(),
            patterns,
        };
        assert_eq!(load_role(&dirs, "coder", ""), "edited coder");
        assert_eq!(load_role(&dirs, "coder", "ui wins"), "ui wins");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_writes_missing_files_and_keeps_a_user_edit() {
        let (root, roles, patterns) = temp_dirs();
        install_set(&roles, ROLE_FILES).unwrap();
        install_set(&patterns, PATTERN_FILES).unwrap();
        assert!(roles.join("coder.md").is_file());
        assert!(patterns.join("coder.j2").is_file());
        std::fs::write(roles.join("coder.md"), "user coder").unwrap();
        install_set(&roles, ROLE_FILES).unwrap();
        assert_eq!(
            std::fs::read_to_string(roles.join("coder.md")).unwrap(),
            "user coder"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn install_replaces_an_unedited_older_shipped_copy() {
        let (root, roles, _) = temp_dirs();
        std::fs::create_dir_all(&roles).unwrap();
        std::fs::write(roles.join("coder.md"), "old shipped").unwrap();
        let mut stamp = BTreeMap::new();
        stamp.insert("coder.md".into(), hash_text("old shipped"));
        write_stamp(&roles.join(".shipped.json"), &stamp).unwrap();
        install_set(&roles, ROLE_FILES).unwrap();
        let now = std::fs::read_to_string(roles.join("coder.md")).unwrap();
        assert!(now.contains("You are a lead engineer"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_channel_without_a_repository_is_freestyle() {
        assert!(freestyle_chat("board-inspection", false));
        assert!(freestyle_chat("free", true));
        assert!(!freestyle_chat("xenon-mesh", true));
        assert!(wants_role_templates(true, false, false));
        assert!(!wants_role_templates(true, false, true));
        assert!(wants_role_templates(true, true, true));
        assert!(!wants_role_templates(false, false, false));
    }
}
