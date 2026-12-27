//! `@name` in a message.
//!
//! A token that matches a model id is a direct prompt to that model. Several
//! model tags ask each of those models. A token that matches a node name does
//! not pick a model. It marks that node so its own screen can highlight it.

pub struct Targets {
    pub models: Vec<String>,
    /// Node names mentioned in the text. The screen highlights them.
    /// The server still routes only `models`.
    #[allow(dead_code)]
    pub nodes: Vec<String>,
    /// `@model:role` pins that model to a role for this turn.
    pub roles: Vec<(String, String)>,
}

fn boundary(rest: &str, len: usize) -> bool {
    match crate::text::from(rest, len).chars().next() {
        None => true,
        Some(':') => role_tail(crate::text::from(rest, len + 1)).is_some(),
        Some(c) => !is_mention_char(c),
    }
}

/// `:coder` after a model id. The role name itself ends the mention.
fn role_tail(rest: &str) -> Option<&str> {
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    if crate::roles::parse_role(&name).is_some() {
        Some(rest.split_at(name.len()).0)
    } else {
        None
    }
}

fn is_mention_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || "._:/-".contains(c)
}

/// Longest known model id wins over a shorter node name inside the same token.
pub fn targets(text: &str, models: &[String], nodes: &[String]) -> Targets {
    let mut found_models = Vec::new();
    let mut found_nodes = Vec::new();
    let mut found_roles = Vec::new();
    let mut offset = 0;
    while let Some(rel) = crate::text::from(text, offset).find('@') {
        let at = offset + rel;
        let rest = crate::text::from(text, at + 1);
        let mut best: Option<&str> = None;
        for id in models {
            if id.is_empty() || !rest.starts_with(id.as_str()) || !boundary(rest, id.len()) {
                continue;
            }
            if best.map(|cur| id.len() > cur.len()).unwrap_or(true) {
                best = Some(id.as_str());
            }
        }
        if let Some(id) = best {
            if !found_models.iter().any(|have: &String| have == id) {
                found_models.push(id.to_string());
            }
            if crate::text::from(rest, id.len()).starts_with(':') {
                if let Some(role) = role_tail(crate::text::from(rest, id.len() + 1)) {
                    found_roles.push((id.to_string(), role.to_string()));
                    offset = at + 1 + id.len() + 1 + role.len();
                    continue;
                }
            }
            offset = at + 1 + id.len();
            continue;
        }
        let token: String = rest.chars().take_while(|c| is_mention_char(*c)).collect();
        let head = token.split('/').next().unwrap_or("");
        if let Some(node) = nodes
            .iter()
            .find(|name| name.eq_ignore_ascii_case(head) && !head.is_empty())
        {
            if !found_nodes
                .iter()
                .any(|have: &String| have.eq_ignore_ascii_case(node))
            {
                found_nodes.push(node.clone());
            }
        }
        offset = at + 1 + head.len().max(1);
    }
    Targets {
        models: found_models,
        nodes: found_nodes,
        roles: found_roles,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_model_tag_is_exact_and_a_node_tag_stays_a_node() {
        let models = vec![
            "routeway/gemma-4-26b-a4b-it-chimerax:free".into(),
            "creative/qwen2.5:14b".into(),
        ];
        let nodes = vec!["creative".into(), "hub".into()];
        let hit = targets(
            "ask @routeway/gemma-4-26b-a4b-it-chimerax:free and @creative please",
            &models,
            &nodes,
        );
        assert_eq!(
            hit.models,
            vec!["routeway/gemma-4-26b-a4b-it-chimerax:free".to_string()]
        );
        assert_eq!(hit.nodes, vec!["creative".to_string()]);
        let only = targets("hello @creative", &models, &nodes);
        assert!(only.models.is_empty());
        assert_eq!(only.nodes, vec!["creative".to_string()]);
        let none = targets("no tags here", &models, &nodes);
        assert!(none.models.is_empty() && none.nodes.is_empty());
        let pinned = targets("ask @creative/qwen2.5:14b:coder now", &models, &nodes);
        assert_eq!(pinned.models, vec!["creative/qwen2.5:14b".to_string()]);
        assert_eq!(
            pinned.roles,
            vec![("creative/qwen2.5:14b".into(), "coder".into())]
        );
    }
}
