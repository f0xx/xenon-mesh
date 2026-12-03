//! Role templates. A file under `/etc/xmeshd/patterns` replaces the copy
//! compiled into the binary. `<family>_<role>.j2` wins over `<role>.j2`.

use minijinja::{Environment, Error};
use serde::Serialize;
use std::path::Path;

const CODER: &str = include_str!("../../patterns/coder.j2");
const ARCHITECT: &str = include_str!("../../patterns/architect.j2");
const REVIEWER: &str = include_str!("../../patterns/reviewer.j2");
const ASSISTANT: &str = include_str!("../../patterns/assistant.j2");

#[derive(Serialize)]
pub struct Exemplar {
    pub task_summary: String,
    pub diff: String,
}

#[derive(Serialize)]
pub struct Material {
    pub node_id: String,
    pub role: String,
    pub channel: String,
    pub model_id: String,
    pub target_ref: String,
    pub tree_oid_short: String,
    pub is_local_small: bool,
    pub round: u32,
    pub avoid_notes: Vec<String>,
    pub exemplars: Vec<Exemplar>,
    pub contract_outlines: String,
    pub source_slices: String,
    pub candidate_diff: String,
    pub previous_delta: Vec<String>,
    pub open_issues: Vec<String>,
    pub relevant_paths: Vec<String>,
}

pub fn render(material: &Material) -> Result<String, Error> {
    let mut env = Environment::new();
    env.set_auto_escape_callback(|_| minijinja::AutoEscape::None);
    let name = format!("{}.j2", material.role);
    let source = load(&material.role, &material.model_id);
    env.add_template(&name, &source)?;
    env.get_template(&name)?.render(material)
}

fn load(role: &str, model_id: &str) -> String {
    let dir = Path::new("/etc/xmeshd/patterns");
    if dir.is_dir() {
        let family = model_id
            .split(['/', ':'])
            .find(|part| !part.is_empty() && *part != "latest")
            .unwrap_or(model_id)
            .replace('/', "_");
        let specific = dir.join(format!("{family}_{role}.j2"));
        if let Ok(text) = std::fs::read_to_string(&specific) {
            return text;
        }
        let role_file = dir.join(format!("{role}.j2"));
        if let Ok(text) = std::fs::read_to_string(&role_file) {
            return text;
        }
    }
    match role {
        "architect" | "supervisor" => ARCHITECT.to_string(),
        "reviewer" | "critic" | "analyst" => REVIEWER.to_string(),
        "assistant" => ASSISTANT.to_string(),
        _ => CODER.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_coder_template_names_the_slice_and_hides_html_escapes() {
        let text = render(&Material {
            node_id: "huge".into(),
            role: "coder".into(),
            channel: "demo".into(),
            model_id: "huge/mesh-coder-7b".into(),
            target_ref: "HEAD".into(),
            tree_oid_short: "abcdef".into(),
            is_local_small: true,
            round: 0,
            avoid_notes: vec![],
            exemplars: vec![],
            contract_outlines: "struct Header { len: u32 }".into(),
            source_slices: "  2 | pub fn parse_header() {}".into(),
            candidate_diff: String::new(),
            previous_delta: vec![],
            open_issues: vec![],
            relevant_paths: vec!["src/net.rs".into()],
        })
        .unwrap();
        assert!(text.contains("[SOURCE_SLICES]"));
        assert!(text.contains("struct Header { len: u32 }"));
        assert!(!text.contains("&gt;"));
        assert!(text.contains("NNN | "));
    }
}
