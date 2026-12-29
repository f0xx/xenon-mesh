//! Role templates. A file under the configured patterns or roles directory
//! replaces the copy compiled into the binary. `<family>_<role>.j2` wins
//! over `<role>.j2`.

use minijinja::{Environment, Error};
use serde::Serialize;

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
    let source = crate::templates::ir_template(&material.role, &material.model_id);
    env.add_template(&name, &source)?;
    env.get_template(&name)?.render(material)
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
