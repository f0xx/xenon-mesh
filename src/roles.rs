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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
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
    if id.contains("phi")
        || id.contains("mistral")
        || id.contains("analyst")
        || id.contains("review")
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
        let explicit = tagged
            .iter()
            .find(|(id, _)| id == model)
            .and_then(|(_, role)| parse_role(role));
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

/// One stage of a role graph. Models in a stage speak in order, then the
/// next stage starts. An empty stage is skipped.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphStep {
    pub role: String,
    pub models: Vec<String>,
}

/// The pipeline for one thread. The order is fixed once a debate starts.
/// The only loop is the return to the first stage. `rounds` is how many
/// times that loop runs. Zero means the config default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleGraph {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub rounds: u32,
    pub steps: Vec<GraphStep>,
}

/// Reviewers, then coders, then assistants. A coder id stays a coder. An
/// assistant id stays an assistant. Everything else starts as a reviewer.
pub fn default_graph(models: &[String]) -> RoleGraph {
    let mut reviewer = Vec::new();
    let mut coder = Vec::new();
    let mut assistant = Vec::new();
    for model in models {
        match infer_role(model) {
            Role::Coder => coder.push(model.clone()),
            Role::Assistant => assistant.push(model.clone()),
            _ => reviewer.push(model.clone()),
        }
    }
    RoleGraph {
        name: String::new(),
        rounds: 0,
        steps: vec![
            GraphStep {
                role: "reviewer".into(),
                models: reviewer,
            },
            GraphStep {
                role: "coder".into(),
                models: coder,
            },
            GraphStep {
                role: "assistant".into(),
                models: assistant,
            },
        ],
    }
}

pub fn validate_graph(graph: &RoleGraph) -> Result<(), String> {
    if graph.steps.is_empty() {
        return Err("the pipeline has no steps".into());
    }
    let mut roles = std::collections::HashSet::new();
    let mut models = std::collections::HashSet::new();
    let mut any = false;
    for step in &graph.steps {
        let Some(role) = parse_role(&step.role) else {
            return Err(format!("unknown role `{}`", step.role));
        };
        if !roles.insert(role) {
            return Err(format!(
                "{} is listed twice. The only loop is the return to the first step, and it stops at the round cap.",
                role.as_str()
            ));
        }
        for model in &step.models {
            let model = model.trim();
            if model.is_empty() {
                return Err("a step names an empty model".into());
            }
            if !models.insert(model.to_string()) {
                return Err(format!("`{model}` is in more than one role"));
            }
            any = true;
        }
    }
    if !any {
        return Err("assign at least one model".into());
    }
    Ok(())
}

/// Normalize role names and drop blank slots. Models named on the graph
/// stay, including ones that are not in the multi-select.
pub fn bind_graph(graph: &RoleGraph, _selected: &[String]) -> Result<RoleGraph, String> {
    let mut graph = graph.clone();
    for step in &mut graph.steps {
        step.role = parse_role(&step.role)
            .map(|role| role.as_str().to_string())
            .unwrap_or_else(|| step.role.clone());
        step.models.retain(|model| !model.trim().is_empty());
    }
    validate_graph(&graph)?;
    Ok(graph)
}

/// The user's round count, or the config value when they left it at zero.
/// The run stops at 20 so a typo cannot loop the lab all afternoon.
pub fn graph_rounds(graph: &RoleGraph, configured: u32) -> u32 {
    let n = if graph.rounds == 0 {
        configured
    } else {
        graph.rounds
    };
    if n == 0 {
        0
    } else {
        n.min(20)
    }
}

/// Seats in pipeline order. Empty stages are omitted.
pub fn graph_pass(graph: &RoleGraph) -> Vec<(String, Role)> {
    let mut out = Vec::new();
    for step in &graph.steps {
        let Some(role) = parse_role(&step.role) else {
            continue;
        };
        for model in &step.models {
            out.push((model.clone(), role));
        }
    }
    out
}

/// How a channel runs a graph. `free` and `free/…` are debate mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelMode {
    Code,
    Debate,
}

pub fn channel_mode(channel: &str) -> ChannelMode {
    let name = channel.trim();
    if name == "free" || name.starts_with("free/") {
        ChannelMode::Debate
    } else {
        ChannelMode::Code
    }
}

/// Tier 0 for a debate channel. Other channels stay at the operator tier
/// until a later promotion step exists.
pub fn trust_tier(channel: &str) -> u8 {
    if channel_mode(channel) == ChannelMode::Debate {
        0
    } else {
        2
    }
}

/// Debate mode ends only when every seat in the pass agreed and nothing is open.
pub fn graph_stops(all_agreed: bool, open_empty: bool) -> bool {
    all_agreed && open_empty
}

/// Code mode stops early when the seat that just spoke returned consensus
/// and nothing is left open.
pub fn code_stops(consensus: bool, open_empty: bool) -> bool {
    consensus && open_empty
}

pub fn pass_agreed(verdicts: &[Verdict]) -> bool {
    !verdicts.is_empty()
        && verdicts
            .iter()
            .all(|verdict| matches!(verdict, Verdict::Consensus))
}

/// The seat that speaks after `index`, or `None` when the pass is over.
/// The next seat is the next entry in pipeline order, never the seat that
/// just spoke. Consensus does not skip the remaining seats.
pub fn graph_next(pass: &[(String, Role)], index: usize) -> Option<usize> {
    pass.get(index)?;
    let next = index + 1;
    if next < pass.len() {
        Some(next)
    } else {
        None
    }
}

pub fn to_yaml(graph: &RoleGraph) -> String {
    let mut out = String::new();
    out.push_str("name: ");
    out.push_str(&yaml_scalar(&graph.name));
    out.push('\n');
    out.push_str("rounds: ");
    out.push_str(&graph.rounds.to_string());
    out.push('\n');
    out.push_str("steps:\n");
    for step in &graph.steps {
        out.push_str("  - role: ");
        out.push_str(&yaml_scalar(&step.role));
        out.push('\n');
        if step.models.is_empty() {
            out.push_str("    models: []\n");
            continue;
        }
        out.push_str("    models:\n");
        for model in &step.models {
            out.push_str("      - ");
            out.push_str(&yaml_scalar(model));
            out.push('\n');
        }
    }
    out
}

pub fn from_yaml(text: &str) -> Result<RoleGraph, String> {
    let mut name = String::new();
    let mut rounds = 0u32;
    let mut steps = Vec::new();
    let mut role: Option<String> = None;
    let mut models: Option<Vec<String>> = None;
    let mut in_models = false;
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("name:") {
            name = yaml_unquote(rest.trim());
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("rounds:") {
            rounds = rest.trim().parse().unwrap_or(0);
            continue;
        }
        if trimmed == "steps:" {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- role:") {
            flush_step(&mut role, &mut models, &mut steps);
            role = Some(yaml_unquote(rest.trim()));
            models = Some(Vec::new());
            in_models = false;
            continue;
        }
        if trimmed == "models:" || trimmed == "models: []" {
            in_models = true;
            if trimmed.ends_with("[]") {
                models = Some(Vec::new());
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            if in_models {
                models
                    .get_or_insert_with(Vec::new)
                    .push(yaml_unquote(rest.trim()));
                continue;
            }
        }
        return Err(format!("pipeline line is not valid: {trimmed}"));
    }
    flush_step(&mut role, &mut models, &mut steps);
    let graph = RoleGraph {
        name,
        rounds,
        steps,
    };
    validate_graph(&graph)?;
    Ok(graph)
}

fn flush_step(
    role: &mut Option<String>,
    models: &mut Option<Vec<String>>,
    steps: &mut Vec<GraphStep>,
) {
    if let Some(role) = role.take() {
        steps.push(GraphStep {
            role,
            models: models.take().unwrap_or_default(),
        });
    }
}

fn yaml_scalar(text: &str) -> String {
    if text.is_empty() {
        return "\"\"".into();
    }
    if text
        .chars()
        .any(|c| c.is_whitespace() || ":'\"#{}[]&*!|>%@`".contains(c))
    {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        text.to_string()
    }
}

fn yaml_unquote(text: &str) -> String {
    let text = text.trim();
    if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        let inner = crate::text::between(text, 1, text.len() - 1);
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    text.to_string()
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
    for role in [
        Role::Coder,
        Role::Reviewer,
        Role::Architect,
        Role::Assistant,
        Role::Hub,
    ] {
        if let Some(best) = preferred(role, weights) {
            if !best.node.is_empty() {
                parts.push(format!("{} {}% {}", role.as_str(), best.weight, best.node));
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
    pub accepted: Vec<String>,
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
    take_think(text).0
}

/// Visible answer and the private thought trace. The thought stays out of later prompts.
pub fn take_think(text: &str) -> (String, String) {
    let mut visible = String::new();
    let mut thought = String::new();
    let mut rest = text;
    loop {
        let open = ["<think>", "<thinking>", "<reasoning>"]
            .iter()
            .filter_map(|tag| rest.find(tag).map(|at| (at, *tag)))
            .min_by_key(|(at, _)| *at);
        let Some((start, tag)) = open else {
            visible.push_str(rest);
            break;
        };
        visible.push_str(crate::text::until(rest, start));
        rest = crate::text::from(rest, start + tag.len());
        let close = match tag {
            "<thinking>" => "</thinking>",
            "<reasoning>" => "</reasoning>",
            _ => "</think>",
        };
        if let Some(end) = rest.find(close) {
            thought.push_str(crate::text::until(rest, end));
            rest = crate::text::from(rest, end + close.len());
        } else {
            thought.push_str(rest);
            break;
        }
    }
    let visible = visible
        .replace("</think>", "")
        .replace("<think>", "")
        .replace("</thinking>", "")
        .replace("<thinking>", "")
        .replace("</reasoning>", "")
        .replace("<reasoning>", "");
    (visible, thought)
}

fn section<'a>(text: &'a str, name: &str) -> &'a str {
    let mut found = "";
    let mut rest = text;
    let header = format!("### {name}");
    while let Some(at) = rest.to_ascii_lowercase().find(&header.to_ascii_lowercase()) {
        let after = crate::text::from(rest, at + header.len());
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
        found = crate::text::until(body, end).trim();
        rest = crate::text::from(body, end);
    }
    found
}

fn fence_diff(text: &str) -> String {
    let mut last = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("```") {
        let after = crate::text::from(rest, at + 3);
        let lang_end = after.find('\n').unwrap_or(after.len());
        let lang = crate::text::until(after, lang_end).trim();
        let body = if lang_end < after.len() {
            crate::text::from(after, lang_end + 1)
        } else {
            ""
        };
        let close = body.find("```").unwrap_or(body.len());
        if lang.starts_with("diff")
            || body.contains("\n+++")
            || body.starts_with("+++")
            || body.contains("\n@@")
        {
            last = crate::text::until(body, close).trim().to_string();
        }
        rest = if close + 3 <= body.len() {
            crate::text::from(body, close + 3)
        } else {
            ""
        };
    }
    last
}

fn bullets(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| line.starts_with('-') || line.starts_with('*') || line.starts_with("1"))
        .map(|line| {
            line.trim_start_matches(['-', '*', ' ', '1', '2', '3', '4', '5', '.', ')'])
                .trim()
                .to_string()
        })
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
    let mut patch = fence_diff(if patch_text.is_empty() {
        &clean
    } else {
        patch_text
    });
    if patch.is_empty() && !patch_text.is_empty() && patch_text.contains("@@") {
        patch = patch_text.to_string();
    }
    let tail_lines: String = clean
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(5)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let verdict_src = if verdict_text.is_empty() {
        tail_lines.as_str()
    } else {
        verdict_text
    };
    let verdict = verdict_of(verdict_src);
    let accepted = accepted_marks(&clean, &patch);
    Piece {
        critique,
        patch,
        verdict,
        accepted,
    }
}

fn accepted_marks(text: &str, current_patch: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed
            .strip_prefix("ACCEPTED:")
            .or_else(|| trimmed.strip_prefix("accepted:"))
        else {
            continue;
        };
        let mark = rest.trim();
        if mark.is_empty() {
            continue;
        }
        if !current_patch.is_empty() && (current_patch.contains(mark) || mark.contains("diff")) {
            out.push(current_patch.to_string());
        } else {
            out.push(mark.to_string());
        }
    }
    out
}

fn verdict_of(text: &str) -> Verdict {
    let upper = text.to_ascii_uppercase();
    let consensus_at = first_token(&upper, "CONSENSUS");
    let reject_at = first_token(&upper, "REJECT");
    match (consensus_at, reject_at) {
        (Some(cons), Some(rej)) if rej < cons => Verdict::Reject(reject_line(text, rej)),
        (Some(_), _) => Verdict::Consensus,
        (None, Some(rej)) => Verdict::Reject(reject_line(text, rej)),
        (None, None) => Verdict::Open,
    }
}

fn first_token(upper: &str, token: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(at) = crate::text::from(upper, from).find(token) {
        let abs = from + at;
        let before = abs
            .checked_sub(1)
            .and_then(|i| upper.as_bytes().get(i))
            .map(|b| !b.is_ascii_alphanumeric())
            .unwrap_or(true);
        let after = abs + token.len();
        let end_ok = upper
            .as_bytes()
            .get(after)
            .map(|b| !b.is_ascii_alphanumeric())
            .unwrap_or(true);
        if before && end_ok {
            return Some(abs);
        }
        from = abs + token.len();
    }
    None
}

fn reject_line(text: &str, at: usize) -> String {
    let rest = text.get(at + "REJECT".len()..).unwrap_or("");
    rest.trim_start_matches(|c: char| c == ':' || c == '`' || c == '*' || c.is_whitespace())
        .chars()
        .take(240)
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rolling {
    pub question: String,
    pub candidate: String,
    pub candidate_author: String,
    /// Role seat that authored the rolling candidate. DR-84 uses this for self-approval.
    pub candidate_author_seat: String,
    pub candidate_turn_id: String,
    /// Git diagnostics from a failed DR-84 apply. Empty when none.
    pub apply_failed: String,
    /// Seats that already `PATCH_REJECT`ed the current `candidate_turn_id`.
    pub patch_rejectors: Vec<String>,
    pub delta: Vec<String>,
    pub open_issues: Vec<String>,
    pub consensus: bool,
    /// Patches a reviewer or architect marked accepted while rejecting the rest.
    pub accepted: Vec<String>,
}

impl Rolling {
    pub fn new(question: &str) -> Self {
        Self {
            question: question.chars().take(2000).collect(),
            candidate: String::new(),
            candidate_author: String::new(),
            candidate_author_seat: String::new(),
            candidate_turn_id: String::new(),
            apply_failed: String::new(),
            patch_rejectors: Vec::new(),
            delta: Vec::new(),
            open_issues: Vec::new(),
            consensus: false,
            accepted: Vec::new(),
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
                for patch in &piece.accepted {
                    if !patch.trim().is_empty() && !self.accepted.iter().any(|have| have == patch) {
                        self.accepted.push(patch.clone());
                    }
                }
                self.absorb_issues(&piece.critique, &line);
                let brief = if line.is_empty() {
                    piece.critique.join("; ")
                } else {
                    line
                };
                self.push_delta(format!(
                    "- [{author}] REJECT: {}",
                    brief.chars().take(300).collect::<String>()
                ));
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

pub fn render_round(
    state: &Rolling,
    role: Role,
    model: &str,
    round: u32,
    max_rounds: u32,
) -> String {
    let mut text = format!(
        "{}\n\n---\nRound {round} of {max_rounds} as `{model}` ({role}).\n\
         The project index is already in the system text. Do not ask for it again.\n\n\
         [ACCEPTED_DIFFS]\n",
        state.question,
        role = role.as_str()
    );
    if state.accepted.is_empty() {
        text.push_str("(none)\n");
    } else {
        for patch in &state.accepted {
            text.push_str("```diff\n");
            text.push_str(&patch.chars().take(8_000).collect::<String>());
            text.push_str("\n```\n");
        }
    }
    text.push_str("\n[CURRENT_CANDIDATE_DIFF]\n");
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
            let after = crate::text::from(rest, pos + cue.len()).trim_start();
            let word: String = after
                .chars()
                .take_while(|c| c.is_ascii_alphabetic())
                .collect();
            if let Some(role) = role_word(&word) {
                found = Some(role);
            }
            rest = crate::text::from(rest, pos + cue.len());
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
    let mentioned: Vec<&String> = models
        .iter()
        .filter(|model| text.contains(model.as_str()))
        .collect();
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
                accepted: vec![],
            },
        );
        state.fold(
            "huge/mesh-coder",
            Piece {
                critique: vec![],
                patch: "diff two".into(),
                verdict: Verdict::Open,
                accepted: vec![],
            },
        );
        assert_eq!(state.candidate, "diff two");
        assert!(state.delta.iter().any(|line| line.contains("superseded")));
        let shown = render_round(&state, Role::Reviewer, "creative/phi4", 1, 3);
        assert!(shown.contains("diff two"));
        assert!(!shown.contains("diff one\n"));
        assert!(shown.contains("[OPEN_ISSUES]"));
        assert!(shown.contains("[ACCEPTED_DIFFS]"));
    }

    #[test]
    fn a_reject_keeps_an_accepted_patch() {
        let mut state = Rolling::new("fix the parser");
        state.candidate = "diff --git a/src/a.rs".into();
        let piece = compact_reply(
            "### CRITIQUE\n- missing test\n### PATCH\n\n### VERDICT\nREJECT\nACCEPTED: src/a.rs\n",
        );
        state.fold("reviewer", piece);
        assert!(!state.accepted.is_empty());
        let shown = render_round(&state, Role::Coder, "coder", 2, 3);
        assert!(shown.contains("[ACCEPTED_DIFFS]"));
        assert!(shown.contains("src/a.rs"));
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
            RoleWeight {
                node: "huge".into(),
                role: "coder".into(),
                weight: 80,
            },
            RoleWeight {
                node: "creative".into(),
                role: "coder".into(),
                weight: 30,
            },
            RoleWeight {
                node: "creative".into(),
                role: "reviewer".into(),
                weight: 70,
            },
            RoleWeight {
                node: "aafanasyeu-lx".into(),
                role: "assistant".into(),
                weight: 90,
            },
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
        assert_eq!(
            preferred(Role::Assistant, &weights).unwrap().node,
            "aafanasyeu-lx"
        );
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

    #[test]
    fn a_role_graph_keeps_its_order_and_rejects_a_repeated_role() {
        let graph = default_graph(&[
            "zenbook/mesh-coder:latest".into(),
            "creative/phi4".into(),
            "aafanasyeu-lx/qwen2.5:1.5b".into(),
        ]);
        assert_eq!(graph.steps[0].role, "reviewer");
        assert_eq!(graph.steps[0].models, vec!["creative/phi4".to_string()]);
        assert_eq!(
            graph.steps[1].models,
            vec!["zenbook/mesh-coder:latest".to_string()]
        );
        assert!(graph.steps[2].models[0].contains("1.5b"));
        let yaml = to_yaml(&graph);
        let back = from_yaml(&yaml).unwrap();
        assert_eq!(back.steps[1].role, "coder");
        let pass = graph_pass(&back);
        assert_eq!(pass[0].1, Role::Reviewer);
        assert_eq!(pass[1].1, Role::Coder);
        assert_eq!(pass[2].1, Role::Assistant);
        assert!(graph_stops(true, true));
        assert!(!graph_stops(false, true));
        assert!(!graph_stops(true, false));
        assert!(code_stops(true, true));
        assert!(!code_stops(false, true));
        assert_eq!(channel_mode("free/hermes-rolling"), ChannelMode::Debate);
        assert_eq!(channel_mode("xenon-mesh"), ChannelMode::Code);
        assert_eq!(trust_tier("free/demo"), 0);
        assert_eq!(trust_tier("xenon-mesh"), 2);
        let mut doubled = graph.clone();
        doubled.steps.push(GraphStep {
            role: "reviewer".into(),
            models: vec!["other".into()],
        });
        assert!(validate_graph(&doubled)
            .unwrap_err()
            .contains("listed twice"));
        let mut shared = graph.clone();
        shared.steps[1].models.push("creative/phi4".into());
        assert!(validate_graph(&shared)
            .unwrap_err()
            .contains("more than one role"));
        let mut counted = graph.clone();
        counted.rounds = 4;
        let counted_back = from_yaml(&to_yaml(&counted)).unwrap();
        assert_eq!(counted_back.rounds, 4);
        assert_eq!(graph_rounds(&counted_back, 6), 4);
        assert_eq!(graph_rounds(&graph, 6), 6);
        let mut huge = graph.clone();
        huge.rounds = 50;
        assert_eq!(graph_rounds(&huge, 6), 20);
        let coders_only = RoleGraph {
            name: "coders".into(),
            rounds: 0,
            steps: vec![
                GraphStep {
                    role: "reviewer".into(),
                    models: vec![],
                },
                GraphStep {
                    role: "coder".into(),
                    models: vec!["zenbook/mesh-coder:latest".into()],
                },
            ],
        };
        let pass = graph_pass(&coders_only);
        assert_eq!(pass.len(), 1);
        assert_eq!(pass[0].1, Role::Coder);
        let back = from_yaml(&to_yaml(&coders_only)).unwrap();
        assert!(back.steps[0].models.is_empty());
        assert_eq!(back.name, "coders");
    }

    #[test]
    fn a_built_pipeline_speaks_before_a_name_that_sorts_first() {
        let graph = RoleGraph {
            name: "built".into(),
            rounds: 2,
            steps: vec![
                GraphStep {
                    role: "coder".into(),
                    models: vec!["zenbook/mesh-coder:latest".into()],
                },
                GraphStep {
                    role: "reviewer".into(),
                    models: vec!["aichat/aichat".into()],
                },
            ],
        };
        let pass = graph_pass(&graph);
        assert_eq!(pass[0].0, "zenbook/mesh-coder:latest");
        assert_eq!(pass[0].1, Role::Coder);
        assert_eq!(pass[1].0, "aichat/aichat");
        let back = from_yaml(&to_yaml(&graph)).unwrap();
        let again = graph_pass(&back);
        assert_eq!(again[0].0, "zenbook/mesh-coder:latest");
        assert_ne!(again[0].0, "aichat/aichat");
    }

    #[test]
    fn a_finished_seat_hands_the_pipeline_to_the_next_model() {
        let graph = RoleGraph {
            name: "pipeline0001".into(),
            rounds: 9,
            steps: vec![
                GraphStep {
                    role: "architect".into(),
                    models: vec![
                        "creative/mesh-reason:latest".into(),
                        "cloud/second-architect".into(),
                    ],
                },
                GraphStep {
                    role: "coder".into(),
                    models: vec!["zenbook/mesh-coder:latest".into()],
                },
                GraphStep {
                    role: "assistant".into(),
                    models: vec!["assistant/pet-coder:latest".into()],
                },
            ],
        };
        let pass = graph_pass(&graph);
        assert_eq!(pass[0].0, "creative/mesh-reason:latest");
        assert_eq!(graph_next(&pass, 0), Some(1));
        assert_eq!(pass[1].0, "cloud/second-architect");
        assert_eq!(graph_next(&pass, 1), Some(2));
        assert_eq!(pass[2].0, "zenbook/mesh-coder:latest");
        assert_eq!(graph_next(&pass, 2), Some(3));
        assert_eq!(pass[3].0, "assistant/pet-coder:latest");
        assert_eq!(graph_next(&pass, 3), None);
        // The seat that just spoke is never selected again as the next stage.
        assert_ne!(graph_next(&pass, 0), Some(0));
        let piece =
            compact_reply("### CRITIQUE\n- none\n### PATCH\nEmpty.\n### VERDICT\n`CONSENSUS:`\n");
        assert_eq!(piece.verdict, Verdict::Consensus);
        assert_eq!(graph_next(&pass, 0), Some(1));
        assert!(!pass_agreed(&[
            Verdict::Consensus,
            Verdict::Reject(String::new())
        ]));
        assert!(pass_agreed(&[Verdict::Consensus, Verdict::Consensus]));
    }

    #[test]
    fn a_consensus_that_mentions_an_earlier_reject_stays_consensus() {
        let piece = compact_reply(
            "### CRITIQUE\n- the earlier reject was a missing path\n### VERDICT\nCONSENSUS:\nThe REJECT was a tool miss.\n",
        );
        assert_eq!(piece.verdict, Verdict::Consensus);
        let bare = compact_reply("### VERDICT\n**CONSENSUS**\n");
        assert_eq!(bare.verdict, Verdict::Consensus);
        let reject = compact_reply("### VERDICT\n`REJECT`\nmissing file\n");
        assert!(matches!(reject.verdict, Verdict::Reject(_)));
    }

    #[test]
    fn a_leftover_think_close_is_dropped() {
        let clean =
            strip_think("read path: no source returned\n\n</think>\n\n### CRITIQUE\n- missing\n");
        assert!(!clean.contains("</think>"));
        assert!(clean.contains("### CRITIQUE"));
        let paired = strip_think("<think>secret</think>\nvisible");
        let (shown, hidden) = take_think("<think>secret</think>\nvisible");
        assert_eq!(shown.trim(), "visible");
        assert_eq!(hidden, "secret");
        assert_eq!(paired.trim(), "visible");
    }
}
