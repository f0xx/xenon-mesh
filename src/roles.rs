//! Weighted lab roles and the rolling state of a debate.
//!
//! Round 0 is the only turn that receives the full project context. Later
//! rounds receive that same system text plus a short state: the current
//! diff, what the previous round changed, and the issues still open.
//! A node advertises several roles with weights. The heaviest matching
//! weight is the host preferred for that work.

use serde::{Deserialize, Serialize};

pub const CODER: &str = include_str!("../patterns/coder.md");
pub const REVIEWER: &str = include_str!("../patterns/reviewer.md");
pub const ARCHITECT: &str = include_str!("../patterns/architect.md");
pub const ASSISTANT: &str = include_str!("../patterns/assistant.md");
pub const HUB: &str = include_str!("../patterns/hub.md");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Hub,
    Reviewer,
    Coder,
    Assistant,
    Architect,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Hub => "hub",
            Self::Reviewer => "reviewer",
            Self::Coder => "coder",
            Self::Assistant => "assistant",
            Self::Architect => "architect",
        }
    }

    pub fn preamble(self) -> &'static str {
        match self {
            Self::Hub => HUB,
            Self::Reviewer => REVIEWER,
            Self::Coder => CODER,
            Self::Assistant => ASSISTANT,
            Self::Architect => ARCHITECT,
        }
    }
}

pub fn parse_role(text: &str) -> Option<Role> {
    match text.trim().to_ascii_lowercase().as_str() {
        "hub" => Some(Role::Hub),
        "reviewer" | "critic" | "analyst" => Some(Role::Reviewer),
        "coder" | "patcher" => Some(Role::Coder),
        "assistant" => Some(Role::Assistant),
        "architect" | "supervisor" => Some(Role::Architect),
        _ => None,
    }
}

/// A node's share of a role, 1–100. Zero is dropped.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoleWeight {
    #[serde(default)]
    pub node: String,
    pub role: String,
    pub weight: u8,
}

pub fn infer_role(model: &str) -> Role {
    let id = model.to_ascii_lowercase();
    if id.contains("embed") || id.contains("nomic") || id.contains("fim") || id.contains("1.5b") {
        return Role::Assistant;
    }
    if id.contains("coder") || id.contains("code") {
        return Role::Coder;
    }
    if id.contains("phi") || id.contains("mistral") || id.contains("analyst") || id.contains("review")
    {
        return Role::Reviewer;
    }
    if id.contains("gemini")
        || id.contains("copilot")
        || id.contains("codex")
        || id.contains("aichat")
        || id.contains("groq")
        || id.contains("claude")
    {
        return Role::Hub;
    }
    Role::Reviewer
}

/// Pair each selected model with a role. An explicit `:role` tag wins.
/// The first reviewer becomes the architect so one seat supervises.
pub fn assign(models: &[String], tagged: &[(String, String)]) -> Vec<(String, Role)> {
    let mut out = Vec::new();
    let mut saw_architect = false;
    for model in models {
        let explicit = tagged.iter().find(|(id, _)| id == model).and_then(|(_, role)| parse_role(role));
        let mut role = explicit.unwrap_or_else(|| infer_role(model));
        if role == Role::Reviewer && !saw_architect {
            role = Role::Architect;
            saw_architect = true;
        }
        if role == Role::Architect {
            saw_architect = true;
        }
        out.push((model.clone(), role));
    }
    out
}

/// Odd rounds are the critic pass. Even rounds are the coder pass.
pub fn speakers(assigned: &[(String, Role)], round: u32) -> Vec<(String, Role)> {
    assigned
        .iter()
        .filter(|(_, role)| {
            if round % 2 == 1 {
                matches!(role, Role::Architect | Role::Reviewer)
            } else {
                matches!(role, Role::Coder)
            }
        })
        .cloned()
        .collect()
}

pub fn preference_line(weights: &[RoleWeight]) -> String {
    let mut parts = Vec::new();
    for role in [Role::Coder, Role::Reviewer, Role::Architect, Role::Assistant, Role::Hub] {
        if let Some(best) = preferred(role, weights) {
            if !best.node.is_empty() {
                parts.push(format!(
                    "{} {}% {}",
                    role.as_str(),
                    best.weight,
                    best.node
                ));
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("Preferred seats: {}.", parts.join("; "))
    }
}

pub fn preferred<'a>(role: Role, weights: &'a [RoleWeight]) -> Option<&'a RoleWeight> {
    weights
        .iter()
        .filter(|row| parse_role(&row.role) == Some(role) && row.weight > 0)
        .max_by_key(|row| row.weight)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Consensus,
    Reject(String),
    Open,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub critique: Vec<String>,
    pub patch: String,
    pub verdict: Verdict,
}

/// +1 when the candidate is accepted, -1 when it is rejected.
pub fn auto_vote(piece: &Piece) -> Option<i32> {
    match &piece.verdict {
        Verdict::Consensus => Some(1),
        Verdict::Reject(_) => Some(-1),
        Verdict::Open => None,
    }
}

pub fn strip_think(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<think>") {
        out.push_str(&rest[..start]);
        rest = &rest[start + "<think>".len()..];
        if let Some(end) = rest.find("</think>") {
            rest = &rest[end + "</think>".len()..];
        } else {
            rest = "";
        }
    }
    out.push_str(rest);
    out
}

fn section<'a>(text: &'a str, name: &str) -> &'a str {
    let mut found = "";
    let mut rest = text;
    let header = format!("### {name}");
    while let Some(at) = rest.to_ascii_lowercase().find(&header.to_ascii_lowercase()) {
        let after = &rest[at + header.len()..];
        let body = after.trim_start_matches(|c: char| c == ':' || c == ' ' || c == '\r');
        let body = body.strip_prefix('\n').unwrap_or(body);
        let end = body
            .find("\n### ")
            .or_else(|| body.find("\n```"))
            .unwrap_or(body.len());
        // A patch section is allowed to contain fences, so stop only at the next heading.
        let end = if name.eq_ignore_ascii_case("PATCH") {
            body.find("\n### ").unwrap_or(body.len())
        } else {
            end
        };
        found = body[..end].trim();
        rest = &body[end..];
    }
    found
}

fn fence_diff(text: &str) -> String {
    let mut last = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("```") {
        let after = &rest[at + 3..];
        let lang_end = after.find('\n').unwrap_or(after.len());
        let lang = after[..lang_end].trim();
        let body = if lang_end < after.len() { &after[lang_end + 1..] } else { "" };
        let close = body.find("```").unwrap_or(body.len());
        if lang.starts_with("diff") || body.contains("\n+++") || body.starts_with("+++") || body.contains("\n@@") {
            last = body[..close].trim().to_string();
        }
        rest = if close + 3 <= body.len() { &body[close + 3..] } else { "" };
    }
    last
}

fn bullets(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('-') || line.starts_with('*') || line.starts_with("1"))
        .map(|line| line.trim_start_matches(['-', '*', ' ', '1', '2', '3', '4', '5', '.', ')']).trim().to_string())
        .filter(|line| !line.is_empty())
        .take(5)
        .collect()
}

pub fn compact_reply(body: &str) -> Piece {
    let clean = strip_think(body);
    let critique_text = section(&clean, "CRITIQUE");
    let patch_text = section(&clean, "PATCH");
    let verdict_text = section(&clean, "VERDICT");
    let mut critique = if critique_text.is_empty() {
        bullets(&clean)
    } else {
        bullets(critique_text)
    };
    if critique.is_empty() && !critique_text.is_empty() {
        critique = critique_text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(5)
            .map(|line| line.to_string())
            .collect();
    }
    let mut patch = fence_diff(if patch_text.is_empty() { &clean } else { patch_text });
    if patch.is_empty() && !patch_text.is_empty() && patch_text.contains("@@") {
        patch = patch_text.to_string();
    }
    let verdict_src = if verdict_text.is_empty() { clean.trim() } else { verdict_text };
    let verdict = if verdict_src.trim_start().starts_with("CONSENSUS:")
        || verdict_src.to_ascii_uppercase().contains("CONSENSUS:")
            && verdict_text.to_ascii_uppercase().contains("CONSENSUS")
    {
        Verdict::Consensus
    } else if let Some(rest) = verdict_src.trim_start().strip_prefix("REJECT:") {
        Verdict::Reject(rest.trim().chars().take(240).collect())
    } else if verdict_src.to_ascii_uppercase().contains("REJECT:") {
        let rest = verdict_src.split_once("REJECT:").map(|(_, r)| r).unwrap_or("");
        Verdict::Reject(rest.trim().chars().take(240).collect())
    } else {
        Verdict::Open
    };
    // A CONSENSUS word inside a critique must not win when the verdict section rejects.
    let verdict = if verdict_text.to_ascii_uppercase().contains("REJECT") {
        if let Verdict::Reject(line) = verdict {
            Verdict::Reject(line)
        } else {
            Verdict::Reject(String::new())
        }
    } else {
        verdict
    };
    Piece { critique, patch, verdict }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rolling {
    pub question: String,
    pub candidate: String,
    pub candidate_author: String,
    pub delta: Vec<String>,
    pub open_issues: Vec<String>,
    pub consensus: bool,
}

impl Rolling {
    pub fn new(question: &str) -> Self {
        Self {
            question: question.chars().take(2000).collect(),
            candidate: String::new(),
            candidate_author: String::new(),
            delta: Vec::new(),
            open_issues: Vec::new(),
            consensus: false,
        }
    }

    pub fn fold(&mut self, author: &str, piece: Piece) {
        if !piece.patch.trim().is_empty() && piece.patch != self.candidate {
            if !self.candidate.is_empty() {
                self.push_delta(format!("- [{author}] previous patch superseded"));
            }
            self.candidate = piece.patch;
            self.candidate_author = author.to_string();
            self.consensus = false;
        }
        match piece.verdict {
            Verdict::Consensus => {
                self.open_issues.clear();
                self.consensus = true;
                self.push_delta(format!("- [{author}] CONSENSUS"));
            }
            Verdict::Reject(line) => {
                self.consensus = false;
                self.absorb_issues(&piece.critique, &line);
                let brief = if line.is_empty() {
                    piece.critique.join("; ")
                } else {
                    line
                };
                self.push_delta(format!("- [{author}] REJECT: {}", brief.chars().take(300).collect::<String>()));
            }
            Verdict::Open => {
                if !piece.critique.is_empty() {
                    self.consensus = false;
                    self.absorb_issues(&piece.critique, "");
                    self.push_delta(format!("- [{author}] {}", piece.critique.join("; ")));
                }
            }
        }
    }

    fn absorb_issues(&mut self, critique: &[String], line: &str) {
        for item in critique {
            if !self.open_issues.iter().any(|have| have == item) {
                self.open_issues.push(item.clone());
            }
        }
        if self.open_issues.is_empty() && !line.trim().is_empty() {
            self.open_issues.push(line.trim().to_string());
        }
        self.open_issues.truncate(5);
    }

    pub fn note(&mut self, line: impl Into<String>) {
        self.push_delta(line.into());
    }

    fn push_delta(&mut self, line: String) {
        if line.trim().is_empty() {
            return;
        }
        self.delta.push(line);
        if self.delta.len() > 8 {
            let drop_n = self.delta.len() - 8;
            self.delta.drain(0..drop_n);
        }
    }
}

pub fn render_round(state: &Rolling, role: Role, model: &str, round: u32, max_rounds: u32) -> String {
    let mut text = format!(
        "{}\n\n---\nRound {round} of {max_rounds} as `{model}` ({role}).\n\
         The project index is already in the system text. Do not ask for it again.\n\n\
         [CURRENT_CANDIDATE_DIFF]\n",
        state.question,
        role = role.as_str()
    );
    if state.candidate.is_empty() {
        text.push_str("(none yet)\n");
    } else {
        text.push_str("```diff\n");
        text.push_str(&state.candidate.chars().take(12_000).collect::<String>());
        text.push_str("\n```\n");
    }
    text.push_str("\n[PREVIOUS_ROUND_DELTA]\n");
    if state.delta.is_empty() {
        text.push_str("(none)\n");
    } else {
        for line in &state.delta {
            text.push_str(line);
            text.push('\n');
        }
    }
    text.push_str("\n[OPEN_ISSUES]\n");
    if state.open_issues.is_empty() {
        text.push_str("(none)\n");
    } else {
        for issue in &state.open_issues {
            text.push_str("- ");
            text.push_str(issue);
            text.push('\n');
        }
    }
    text.push_str(&format!(
        "\nThis turn you are the {}.\nAn earlier role in this thread does not apply.\n",
        role.as_str()
    ));
    text
}

/// The role for this turn replaces whatever this model was asked to be earlier.
pub fn seat_text(role: Role, custom: &str) -> String {
    let body = if custom.trim().is_empty() {
        role.preamble().to_string()
    } else {
        custom.trim().to_string()
    };
    format!(
        "This turn you are the {}.\nAn earlier role in this thread does not apply.\n\n{body}",
        role.as_str()
    )
}

/// "you are the orchestrator now" and the same shape for the other roles.
pub fn prose_role(text: &str) -> Option<Role> {
    let lower = text.to_ascii_lowercase();
    let mut found = None;
    for cue in [
        "you are the ",
        "you are ",
        "you're the ",
        "you're ",
        "your role is ",
        "you are now the ",
        "you are now ",
    ] {
        let mut rest = lower.as_str();
        while let Some(pos) = rest.find(cue) {
            let after = rest[pos + cue.len()..].trim_start();
            let word: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            if let Some(role) = role_word(&word) {
                found = Some(role);
            }
            rest = &rest[pos + cue.len()..];
        }
    }
    found
}

fn role_word(word: &str) -> Option<Role> {
    match word {
        "orchestrator" | "supervisor" | "architect" => Some(Role::Architect),
        "coder" | "patcher" => Some(Role::Coder),
        "reviewer" | "critic" | "analyst" => Some(Role::Reviewer),
        "assistant" => Some(Role::Assistant),
        "hub" => Some(Role::Hub),
        _ => None,
    }
}

/// Bind a prose role to the models this message names, or to every model in the turn.
pub fn bind_prose(text: &str, models: &[String]) -> Vec<(String, String)> {
    let Some(role) = prose_role(text) else {
        return Vec::new();
    };
    let mentioned: Vec<&String> = models.iter().filter(|model| text.contains(model.as_str())).collect();
    let targets: Vec<&String> = if mentioned.is_empty() {
        models.iter().collect()
    } else {
        mentioned
    };
    targets
        .into_iter()
        .map(|model| (model.clone(), role.as_str().to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_review_keeps_the_latest_patch_and_drops_the_essay() {
        let raw = "<think>long private trace</think>\n\
### CRITIQUE\n\
- src/net.rs:40 no overflow check at offset + len\n\
- src/net.rs:88 descriptor is not closed\n\
### PATCH\n\
```diff\n\
--- a/src/net.rs\n\
+++ b/src/net.rs\n\
@@ -1 +1 @@\n\
-old\n\
+new\n\
```\n\
### VERDICT\n\
REJECT: overflow\n";
        let piece = compact_reply(raw);
        assert!(piece.patch.contains("+new"));
        assert!(!piece.patch.contains("private trace"));
        assert_eq!(piece.critique.len(), 2);
        assert!(matches!(piece.verdict, Verdict::Reject(_)));
        assert_eq!(auto_vote(&piece), Some(-1));
    }

    #[test]
    fn a_newer_patch_supersedes_the_old_one() {
        let mut state = Rolling::new("fix the parser");
        state.fold(
            "huge/mesh-coder",
            Piece {
                critique: vec![],
                patch: "diff one".into(),
                verdict: Verdict::Open,
            },
        );
        state.fold(
            "huge/mesh-coder",
            Piece {
                critique: vec![],
                patch: "diff two".into(),
                verdict: Verdict::Open,
            },
        );
        assert_eq!(state.candidate, "diff two");
        assert!(state.delta.iter().any(|line| line.contains("superseded")));
        let shown = render_round(&state, Role::Reviewer, "creative/phi4", 1, 3);
        assert!(shown.contains("diff two"));
        assert!(!shown.contains("diff one\n"));
        assert!(shown.contains("[OPEN_ISSUES]"));
    }

    #[test]
    fn consensus_clears_issues_and_votes_up() {
        let mut state = Rolling::new("q");
        state.open_issues.push("bounds".into());
        let piece = compact_reply("### CRITIQUE\n- ok\n### PATCH\n\n### VERDICT\nCONSENSUS:\n");
        assert_eq!(auto_vote(&piece), Some(1));
        state.fold("creative/phi4", piece);
        assert!(state.consensus);
        assert!(state.open_issues.is_empty());
    }

    #[test]
    fn the_heaviest_coder_is_preferred_and_rounds_alternate() {
        let weights = vec![
            RoleWeight { node: "huge".into(), role: "coder".into(), weight: 80 },
            RoleWeight { node: "creative".into(), role: "coder".into(), weight: 30 },
            RoleWeight { node: "creative".into(), role: "reviewer".into(), weight: 70 },
            RoleWeight { node: "aafanasyeu-lx".into(), role: "assistant".into(), weight: 90 },
        ];
        assert_eq!(
            prose_role("you are the orchestrator now").unwrap(),
            Role::Architect
        );
        assert_eq!(
            bind_prose(
                "@creative/phi4 you are coder now",
                &["creative/phi4".into(), "huge/mesh-coder-7b".into()],
            ),
            vec![("creative/phi4".into(), "coder".into())]
        );
        assert!(seat_text(Role::Coder, "custom seat").contains("does not apply"));
        assert!(seat_text(Role::Coder, "custom seat").contains("custom seat"));
        assert_eq!(preferred(Role::Coder, &weights).unwrap().node, "huge");
        assert_eq!(preferred(Role::Assistant, &weights).unwrap().node, "aafanasyeu-lx");
        let assigned = assign(
            &[
                "huge/mesh-coder-7b".into(),
                "creative/phi4:14b".into(),
                "creative/qwen2.5-coder:14b".into(),
            ],
            &[("huge/mesh-coder-7b".into(), "coder".into())],
        );
        assert_eq!(assigned[0].1, Role::Coder);
        assert_eq!(assigned[1].1, Role::Architect);
        assert_eq!(assigned[2].1, Role::Coder);
        let critics = speakers(&assigned, 1);
        assert!(critics.iter().all(|(_, role)| *role == Role::Architect));
        let coders = speakers(&assigned, 2);
        assert_eq!(coders.len(), 2);
    }
}
