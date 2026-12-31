//! Native tool calls, capability cache, turn budget, and flight eviction.

use crate::config::{AppConfig, Sampling};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolMode {
    Unknown,
    Native,
    Fence,
    #[allow(dead_code)]
    Off,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CapabilityKey {
    provider_id: String,
    model_id: String,
    api_kind: String,
}

struct CacheRow {
    mode: ToolMode,
    at: Instant,
    generation: u64,
}

#[derive(Default)]
pub struct CapabilityCache {
    generation: Mutex<u64>,
    rows: Mutex<HashMap<CapabilityKey, CacheRow>>,
}

impl CapabilityCache {
    pub fn bump(&self) {
        if let Ok(mut generation) = self.generation.lock() {
            *generation = generation.saturating_add(1);
        }
        if let Ok(mut rows) = self.rows.lock() {
            rows.clear();
        }
    }

    pub fn get(&self, provider: &str, model: &str, kind: &str, ttl: Duration) -> ToolMode {
        let key = CapabilityKey {
            provider_id: provider.into(),
            model_id: model.into(),
            api_kind: kind.into(),
        };
        let generation = self.generation.lock().ok().map(|g| *g).unwrap_or(0);
        let Ok(rows) = self.rows.lock() else {
            return ToolMode::Unknown;
        };
        match rows.get(&key) {
            Some(row) if row.generation != generation => ToolMode::Unknown,
            Some(row) if row.mode == ToolMode::Fence && row.at.elapsed() > ttl => ToolMode::Unknown,
            Some(row) => row.mode,
            None => ToolMode::Unknown,
        }
    }

    pub fn put(&self, provider: &str, model: &str, kind: &str, mode: ToolMode) {
        let key = CapabilityKey {
            provider_id: provider.into(),
            model_id: model.into(),
            api_kind: kind.into(),
        };
        let generation = self.generation.lock().ok().map(|g| *g).unwrap_or(0);
        if let Ok(mut rows) = self.rows.lock() {
            rows.insert(
                key,
                CacheRow {
                    mode,
                    at: Instant::now(),
                    generation,
                },
            );
        }
    }
}

#[derive(Default)]
pub struct ToolAccum {
    slots: Vec<PartialCall>,
}

#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolAccum {
    pub fn push_delta(&mut self, value: &Value) {
        let Some(items) = value
            .pointer("/choices/0/delta/tool_calls")
            .or_else(|| value.pointer("/choices/0/message/tool_calls"))
            .or_else(|| value.pointer("/message/tool_calls"))
            .and_then(Value::as_array)
        else {
            return;
        };
        for (fallback, item) in items.iter().enumerate() {
            let index = item
                .get("index")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(if items.len() == 1 { 0 } else { fallback });
            if self.slots.len() <= index {
                self.slots.resize_with(index + 1, PartialCall::default);
            }
            let Some(slot) = self.slots.get_mut(index) else {
                continue;
            };
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                if !id.is_empty() {
                    slot.id = id.to_string();
                }
            }
            if let Some(name) = item.pointer("/function/name").and_then(Value::as_str) {
                if !name.is_empty() {
                    slot.name = name.to_string();
                }
            }
            if let Some(args) = item.pointer("/function/arguments").and_then(Value::as_str) {
                slot.arguments.push_str(args);
            } else if let Some(args) = item.pointer("/function/arguments") {
                if !args.is_null() {
                    slot.arguments.push_str(&args.to_string());
                }
            }
        }
    }

    pub fn finish(self) -> Vec<ToolCall> {
        self.slots
            .into_iter()
            .enumerate()
            .filter(|(_, slot)| !slot.name.is_empty())
            .map(|(idx, slot)| ToolCall {
                id: if slot.id.is_empty() {
                    format!("call_{idx}")
                } else {
                    slot.id
                },
                name: slot.name,
                arguments: slot.arguments,
            })
            .collect()
    }
}

/// Argument text from one streamed `tool_calls` delta, used for live meters.
pub fn tool_delta_text(value: &Value) -> String {
    let Some(items) = value
        .pointer("/choices/0/delta/tool_calls")
        .or_else(|| value.pointer("/choices/0/message/tool_calls"))
        .or_else(|| value.pointer("/message/tool_calls"))
        .and_then(Value::as_array)
    else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        if let Some(name) = item.pointer("/function/name").and_then(Value::as_str) {
            out.push_str(name);
        }
        if let Some(args) = item.pointer("/function/arguments").and_then(Value::as_str) {
            out.push_str(args);
        }
    }
    out
}

pub fn finish_reason(value: &Value) -> Option<String> {
    value
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

pub fn call_ready(call: &ToolCall) -> bool {
    call_to_lookup(call).is_some()
}

/// Fence text the lookup loop already understands, built from native calls.
pub fn calls_as_fences(calls: &[ToolCall]) -> String {
    let mut out = String::new();
    for call in calls {
        if let Some(lookup) = call_to_lookup(call) {
            out.push_str("```");
            out.push_str(&lookup.kind);
            out.push('\n');
            out.push_str(&lookup.query);
            out.push_str("\n```\n");
        } else if !call.name.trim().is_empty() {
            out.push_str("```");
            out.push_str(call.name.trim());
            out.push('\n');
            out.push_str(call.arguments.trim());
            out.push_str("\n```\n");
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct SessionTools {
    pub enabled: Vec<String>,
    pub interpreters: Vec<String>,
    pub check_registered: bool,
    /// Local and mesh-peer sandbox runs keep the host network. Cloud stays isolated.
    pub allow_net: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallIssue {
    Ready,
    Malformed,
    Unavailable(String),
}

pub fn canonical_name(name: &str) -> &str {
    match name {
        "read" | "file" => "read_range",
        "grep" | "find" => "text_search",
        "rag" | "search_code" => "semantic_search",
        "search" => "web",
        "url" => "fetch",
        "delegate" => "agent",
        "bash" | "sh" => "exec",
        "otsn" => "run_script",
        other => other,
    }
}

pub fn classify_call(call: &ToolCall, session: &SessionTools) -> CallIssue {
    let name = canonical_name(&call.name);
    if serde_json::from_str::<Value>(&call.arguments).is_err() {
        return CallIssue::Malformed;
    }
    if !known_tool(name) {
        return CallIssue::Unavailable(format!("tool `{name}` is not available"));
    }
    if !session.enabled.iter().any(|item| item == name) {
        return CallIssue::Unavailable(disabled_reason(name, session));
    }
    if call_to_lookup(call).is_none() {
        return CallIssue::Malformed;
    }
    CallIssue::Ready
}

fn known_tool(name: &str) -> bool {
    matches!(
        name,
        "read_range"
            | "symbol_search"
            | "text_search"
            | "semantic_search"
            | "web"
            | "fetch"
            | "agent"
            | "branch"
            | "list_files"
            | "git_diff"
            | "check"
            | "exec"
            | "run_script"
            | "knowledge_search"
            | "propose_knowledge"
    )
}

fn disabled_reason(name: &str, session: &SessionTools) -> String {
    if name == "check" && !session.check_registered {
        return "check is unavailable: git.verify_command is not configured".into();
    }
    format!("tool `{name}` is not available")
}

pub fn unavailable_body(name: &str, reason: &str, session: &SessionTools) -> String {
    format!(
        "Error: tool '{name}' is not available ({reason}). Enabled tools in this session: {}. Use exact parameter names from the schema.",
        session.enabled.join(", ")
    )
}

pub fn malformed_body(name: &str) -> String {
    format!(
        "tool call `{name}` was incomplete or invalid. Repeat it with complete JSON arguments that match the schema."
    )
}

pub fn openai_tools() -> Value {
    openai_tools_for(&SessionTools {
        enabled: vec![
            "read_range".into(),
            "symbol_search".into(),
            "text_search".into(),
            "semantic_search".into(),
            "web".into(),
            "fetch".into(),
            "list_files".into(),
            "git_diff".into(),
        ],
        interpreters: Vec::new(),
        check_registered: false,
        allow_net: false,
    })
}

pub fn openai_tools_for(session: &SessionTools) -> Value {
    let mut tools = vec![
        tool(
            "read_range",
            "Read a repo-relative file range.",
            json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "start": {"type": "integer"},
                    "end": {"type": "integer"}
                },
                "required": ["path"]
            }),
        ),
        tool(
            "symbol_search",
            "Find a symbol or path in the IR index.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
        ),
        tool(
            "text_search",
            "Case-insensitive text search. Hits are exact lines.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
        ),
        tool(
            "semantic_search",
            "Nearest code chunks. These are not definitions.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
        ),
        tool(
            "web",
            "Search the web.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            }),
        ),
        tool(
            "fetch",
            "Fetch one URL.",
            json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            }),
        ),
        tool(
            "list_files",
            "List files in the pinned tree. Cap 200 entries.",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            }),
        ),
        tool(
            "git_diff",
            "Diff the pinned tree against the candidate PATCH.",
            json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "additionalProperties": false
            }),
        ),
        tool(
            "check",
            "Run git.verify_command in the DR-80 sandbox.",
            json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        ),
        tool(
            "exec",
            "Run one command in the DR-80 sandbox.",
            json!({
                "type": "object",
                "properties": {"command": {"type": "string"}},
                "required": ["command"],
                "additionalProperties": false
            }),
        ),
        tool(
            "knowledge_search",
            "Search optional DR-87 knowledge cards.",
            json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "tag": {"type": "string"},
                    "limit": {"type": "integer"}
                },
                "required": ["query"]
            }),
        ),
        tool(
            "propose_knowledge",
            "Submit a quarantined knowledge card proposal.",
            json!({
                "type": "object",
                "properties": {
                    "rel_path": {"type": "string"},
                    "title": {"type": "string"},
                    "tags": {"type": "array", "items": {"type": "string"}},
                    "avoid": {"type": "boolean"},
                    "body_markdown": {"type": "string"}
                },
                "required": ["rel_path", "title", "body_markdown"]
            }),
        ),
        tool(
            "run_script",
            "Run a one-time python3 or sh script in the DR-80 sandbox.",
            json!({
                "type": "object",
                "properties": {
                    "interpreter": {"type": "string", "enum": session.interpreters},
                    "code": {"type": "string"}
                },
                "required": ["interpreter", "code"],
                "additionalProperties": false
            }),
        ),
    ];
    tools.retain(|item| {
        item.pointer("/function/name")
            .and_then(Value::as_str)
            .is_some_and(|name| session.enabled.iter().any(|enabled| enabled == name))
    });
    Value::Array(tools)
}

fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters
        }
    })
}

pub fn call_to_lookup(call: &ToolCall) -> Option<crate::browse::Lookup> {
    let args: Value = serde_json::from_str(&call.arguments).ok()?;
    let kind = match canonical_name(&call.name) {
        "read_range" => "read",
        "text_search" => "grep",
        "symbol_search" => "symbol",
        "semantic_search" => "rag",
        "web" => "web",
        "fetch" => "fetch",
        "list_files" => "list_files",
        "git_diff" => "git_diff",
        "check" => "check",
        "exec" => "exec",
        "run_script" => "run_script",
        "knowledge_search" => "knowledge_search",
        "propose_knowledge" => "propose_knowledge",
        _ => return None,
    };
    let query = if kind == "read" {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let start = args.get("start").and_then(Value::as_u64).unwrap_or(0);
        let end = args.get("end").and_then(Value::as_u64).unwrap_or(0);
        if start > 0 && end >= start {
            format!("{path}:{start}-{end}")
        } else {
            path.to_string()
        }
    } else if kind == "fetch" {
        args.get("url")
            .or_else(|| args.get("query"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else if kind == "list_files" || kind == "git_diff" {
        args.get("path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else if kind == "check" {
        "check".into()
    } else if kind == "exec" {
        args.get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else if kind == "knowledge_search" || kind == "propose_knowledge" {
        args.to_string()
    } else if kind == "run_script" {
        let interpreter = args
            .get("interpreter")
            .and_then(Value::as_str)
            .unwrap_or("");
        let code = args.get("code").and_then(Value::as_str).unwrap_or("");
        if interpreter != "python3" && interpreter != "sh" {
            return None;
        }
        if code.trim().is_empty() || code.len() > 32_768 {
            return None;
        }
        if args
            .as_object()
            .is_some_and(|map| map.keys().any(|key| key != "interpreter" && key != "code"))
        {
            return None;
        }
        serde_json::json!({"interpreter": interpreter, "code": code}).to_string()
    } else {
        args.get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if query.trim().is_empty()
        && kind != "list_files"
        && kind != "git_diff"
        && kind != "check"
        && kind != "knowledge_search"
        && kind != "propose_knowledge"
    {
        None
    } else {
        Some(crate::browse::Lookup {
            kind: kind.into(),
            query,
        })
    }
}

pub fn tool_field_error(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    low.contains("tool") || low.contains("function")
}

pub fn context_error(body: &str) -> bool {
    let low = body.to_ascii_lowercase();
    low.contains("context") || low.contains("token")
}

#[derive(Clone, Debug)]
pub struct Knobs {
    pub protocol: String,
    pub probe_ttl: Duration,
    pub turn_char_budget: u32,
    pub read_max_chars: u32,
    pub rounds_max: u32,
    pub calls_per_round: u32,
    pub local_timeout: Duration,
    pub remote_timeout: Duration,
    pub lift_thought_fences: bool,
    pub status_poll_path: String,
}

impl Default for Knobs {
    fn default() -> Self {
        Self {
            protocol: "auto".into(),
            probe_ttl: Duration::from_secs(300),
            turn_char_budget: 0,
            read_max_chars: 12_000,
            rounds_max: 8,
            calls_per_round: 6,
            local_timeout: Duration::from_secs(5),
            remote_timeout: Duration::from_secs(60),
            lift_thought_fences: true,
            status_poll_path: String::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderClass {
    NodeLocal,
    MeshPeer,
    Cloud,
}

/// Whether sandbox `check`, `exec`, and `run_script` are on for this seat.
/// Cloud stays off unless config sets `sandbox_tools: true`. Local and
/// mesh-peer stay on unless config sets `false` or the chat checkbox is off.
pub fn sandbox_tools_on(class: ProviderClass, config: Option<bool>, ui_on: bool) -> bool {
    if class == ProviderClass::Cloud {
        config.unwrap_or(false)
    } else {
        config.unwrap_or(true) && ui_on
    }
}

pub fn session_tools(
    class: ProviderClass,
    visibility: &str,
    role: Option<&str>,
    sandbox: bool,
    check_registered: bool,
    interpreters: &[String],
    sandbox_tools: bool,
) -> SessionTools {
    let mut enabled = vec![
        "read_range".into(),
        "symbol_search".into(),
        "text_search".into(),
        "semantic_search".into(),
        "web".into(),
        "fetch".into(),
        "list_files".into(),
        "git_diff".into(),
    ];
    let _ = (class, visibility, role);
    if sandbox && sandbox_tools {
        if check_registered {
            enabled.push("check".into());
        }
        enabled.push("exec".into());
        if !interpreters.is_empty() {
            enabled.push("run_script".into());
        }
    }
    SessionTools {
        enabled,
        interpreters: interpreters.to_vec(),
        check_registered,
        allow_net: class != ProviderClass::Cloud,
    }
}

pub fn enable_knowledge_tools(
    session: &mut SessionTools,
    channel: &str,
    visibility: &str,
    role: Option<&str>,
    class: ProviderClass,
    knowledge_on: bool,
) {
    if !knowledge_on || crate::quarantine::skips_repo_context(channel) {
        return;
    }
    let vis = crate::storage::normalize_visibility(visibility).unwrap_or("private");
    let private = vis == "private";
    let cloud = class == ProviderClass::Cloud;
    if !(cloud && private) {
        session.enabled.push("knowledge_search".into());
    }
    let role = role.unwrap_or("");
    let proposer = matches!(role, "architect" | "coder" | "assistant" | "reviewer");
    if proposer && !private {
        session.enabled.push("propose_knowledge".into());
    }
}

pub fn knobs_for(cfg: &AppConfig, model: &str) -> Knobs {
    let mut knobs = Knobs::default();
    let trimmed = model.trim();
    let (provider_id, bare) = trimmed
        .split_once('/')
        .map(|(a, b)| (a, b))
        .unwrap_or(("", trimmed));
    if let Some(provider) = cfg.models.providers.iter().find(|p| p.id == provider_id) {
        knobs.protocol = provider.tool_protocol.clone();
        knobs.probe_ttl = Duration::from_secs(provider.tool_probe_ttl_s.max(1));
        knobs.turn_char_budget = provider.turn_char_budget;
        knobs.read_max_chars = provider.read_max_chars.max(1);
        knobs.rounds_max = provider.tool_rounds_max.max(1);
        knobs.calls_per_round = provider.tool_calls_per_round.max(1);
        knobs.local_timeout = Duration::from_secs(provider.tool_local_timeout_s.max(1));
        knobs.remote_timeout = Duration::from_secs(provider.tool_remote_timeout_s.max(1));
        knobs.lift_thought_fences = provider.lift_thought_fences;
        knobs.status_poll_path = provider.status_poll_path.clone();
    }
    let overlay = |knobs: &mut Knobs, sampling: &Sampling| {
        if let Some(protocol) = sampling.tool_protocol.as_deref() {
            knobs.protocol = protocol.to_string();
        }
        if let Some(ttl) = sampling.tool_probe_ttl_s {
            knobs.probe_ttl = Duration::from_secs(ttl.max(1));
        }
        if let Some(budget) = sampling.turn_char_budget {
            knobs.turn_char_budget = budget;
        }
        if let Some(chars) = sampling.read_max_chars {
            knobs.read_max_chars = chars.max(1);
        }
        if let Some(rounds) = sampling.tool_rounds_max {
            knobs.rounds_max = rounds.max(1);
        }
        if let Some(calls) = sampling.tool_calls_per_round {
            knobs.calls_per_round = calls.max(1);
        }
        if let Some(secs) = sampling.tool_local_timeout_s {
            knobs.local_timeout = Duration::from_secs(secs.max(1));
        }
        if let Some(secs) = sampling.tool_remote_timeout_s {
            knobs.remote_timeout = Duration::from_secs(secs.max(1));
        }
        if let Some(lift) = sampling.lift_thought_fences {
            knobs.lift_thought_fences = lift;
        }
        if let Some(path) = sampling.status_poll_path.as_deref() {
            knobs.status_poll_path = path.to_string();
        }
    };
    overlay(&mut knobs, &cfg.models.sampling);
    if let Some(exact) = cfg.models.model_sampling.get(bare) {
        overlay(&mut knobs, exact);
    }
    if let Some(exact) = cfg.models.model_sampling.get(trimmed) {
        overlay(&mut knobs, exact);
    }
    knobs
}

pub fn effective_window(model: &str, num_ctx: Option<u32>, discovered: Option<u32>) -> u32 {
    match (discovered.filter(|n| *n > 0), num_ctx.filter(|n| *n > 0)) {
        (Some(found), Some(ctx)) => ctx.min(found),
        (Some(found), None) => found,
        (None, Some(ctx)) => ctx,
        (None, None) => crate::pulse::window_for(model, None),
    }
}

pub fn prompt_chars(window: u32, max_tokens: Option<u32>) -> u32 {
    let window = window.max(1);
    let raw = max_tokens.filter(|n| *n > 0).unwrap_or(window / 4);
    let reserve = if window < 512 {
        window / 2
    } else {
        raw.clamp(256, window / 2)
    };
    window.saturating_sub(reserve).saturating_mul(3)
}

/// Generation cap when the operator left `max_tokens` unset.
/// The prompt already occupies part of the window, so the completion may use the rest.
pub fn completion_cap(window: u32, prompt_tokens: u32) -> u32 {
    let window = window.max(256);
    window.saturating_sub(prompt_tokens).max(256).min(window)
}

pub fn flight_chars(prompt: u32, system: &str, history_chars: usize, cap: u32) -> u32 {
    let used = system.chars().count().saturating_add(history_chars) as u32;
    let left = prompt.saturating_sub(used);
    if cap > 0 {
        left.min(cap)
    } else {
        left
    }
}

pub fn shrink_to(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    text.chars().take(max_chars).collect()
}

#[derive(Clone, Debug, Default)]
pub struct LedgerRow {
    pub tool: String,
    pub path: String,
    pub start: u32,
    pub end: u32,
    pub content_hash: String,
    pub body: String,
}

#[derive(Default)]
pub struct ToolLedger {
    pub seen: Vec<LedgerRow>,
}

impl ToolLedger {
    pub fn peek(&self, tool: &str, query: &str) -> Option<String> {
        let (path, start, end) = split_query(tool, query);
        self.seen
            .iter()
            .find(|row| {
                row.tool == tool && row.path == path && row.start == start && row.end == end
            })
            .map(|row| {
                if tool == "read" {
                    format!(
                        "already read in this turn, hash {}, lines {}-{}",
                        row.content_hash, row.start, row.end
                    )
                } else if row.body.trim().is_empty() {
                    format!(
                        "already ran in this turn, hash {}, 0 lines",
                        row.content_hash
                    )
                } else {
                    row.body.clone()
                }
            })
    }

    pub fn remember(&mut self, tool: &str, query: &str, body: &str) {
        if self.peek(tool, query).is_some() {
            return;
        }
        let (path, start, end) = split_query(tool, query);
        self.seen.push(LedgerRow {
            tool: tool.into(),
            path,
            start,
            end,
            content_hash: format!("{:x}", md5_like(body)),
            body: body.to_string(),
        });
    }
}

fn split_query(tool: &str, query: &str) -> (String, u32, u32) {
    if tool == "read" {
        if let Ok((path, range)) = crate::browse::parse_read_spec(query) {
            let (start, end) = range.map(|(a, b)| (a as u32, b as u32)).unwrap_or((0, 0));
            return (path, start, end);
        }
    }
    (query.to_string(), 0, 0)
}

fn md5_like(text: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Evict oldest native tool groups until the flight fits `budget` characters.
/// The newest tool group stays readable so the seat can still write from it.
pub fn evict_flight(turns: &mut Vec<crate::models::ChatTurn>, budget: usize) {
    let mut digest = String::new();
    while flight_len(turns) > budget {
        let groups = tool_group_starts(turns);
        let Some((start, end)) = groups.first().copied() else {
            break;
        };
        if groups.len() == 1 {
            truncate_tool_group(turns, start, end, budget);
            break;
        }
        let ids: Vec<String> = turns
            .get(start)
            .map(|turn| turn.tool_calls.iter().map(|call| call.id.clone()).collect())
            .unwrap_or_default();
        let already_stub = turns.get(start + 1..end).unwrap_or(&[]).iter().all(|turn| {
            turn.text.starts_with("already read")
                || turn.text.starts_with("already ran")
                || turn.text.starts_with("evicted")
        });
        if !already_stub {
            for turn in turns.iter_mut().take(end).skip(start + 1) {
                if ids.iter().any(|id| id == &turn.tool_call_id) {
                    let hash = format!("{:x}", md5_like(&turn.text));
                    digest.push_str(&format!("{} hash {hash}\n", turn.tool_call_id));
                    turn.text = format!("evicted, hash {hash}");
                }
            }
            continue;
        }
        turns.drain(start..end);
        write_tool_digest(turns, &digest);
    }
}

fn tool_group_starts(turns: &[crate::models::ChatTurn]) -> Vec<(usize, usize)> {
    let mut groups = Vec::new();
    let mut i = 0;
    while i < turns.len() {
        if turns.get(i).is_some_and(|turn| !turn.tool_calls.is_empty()) {
            let mut end = i + 1;
            while end < turns.len() && turns.get(end).is_some_and(|turn| turn.role == "tool") {
                end += 1;
            }
            groups.push((i, end));
            i = end;
        } else {
            i += 1;
        }
    }
    groups
}

fn truncate_tool_group(
    turns: &mut [crate::models::ChatTurn],
    start: usize,
    end: usize,
    budget: usize,
) {
    let keep = budget.max(2_000);
    for turn in turns.iter_mut().take(end).skip(start + 1) {
        if turn.role == "tool" && turn.text.chars().count() > keep {
            turn.text = shrink_to(&turn.text, keep);
        }
    }
}

fn write_tool_digest(turns: &mut Vec<crate::models::ChatTurn>, digest: &str) {
    if digest.trim().is_empty() {
        return;
    }
    if let Some(slot) = turns
        .iter_mut()
        .find(|turn| turn.role == "system" && turn.text.starts_with("tool digest:"))
    {
        slot.text = format!("tool digest:\n{digest}");
    } else {
        turns.insert(
            0,
            crate::models::ChatTurn {
                role: "system".into(),
                text: format!("tool digest:\n{digest}"),
                attachments: vec![],
                tool_calls: vec![],
                tool_call_id: String::new(),
            },
        );
    }
}

fn flight_len(turns: &[crate::models::ChatTurn]) -> usize {
    turns
        .iter()
        .map(|turn| {
            turn.text.chars().count()
                + turn
                    .tool_calls
                    .iter()
                    .map(|c| c.arguments.chars().count())
                    .sum::<usize>()
        })
        .sum()
}

pub fn discovered_from_model(value: &Value) -> Option<u32> {
    ["context_window", "context_length", "max_model_len"]
        .iter()
        .filter_map(|key| value.get(*key).and_then(Value::as_u64))
        .filter(|n| *n > 0)
        .map(|n| n as u32)
        .min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tool_deltas_assemble_by_index() {
        let mut accum = ToolAccum::default();
        accum.push_delta(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_range","arguments":"{\"path\":"}}]}}]}));
        accum.push_delta(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"src/browse.rs\"}"}}]}}]}));
        let calls = accum.finish();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "c1");
        assert_eq!(calls[0].name, "read_range");
        assert!(calls[0].arguments.contains("src/browse.rs"));
    }

    #[test]
    fn truncated_tool_call_is_kept_for_a_retry() {
        let mut accum = ToolAccum::default();
        accum.push_delta(&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"read_range","arguments":"{\"path\":"}}]}}]}));
        let calls = accum.finish();
        assert_eq!(calls.len(), 1);
        let mut ollama = ToolAccum::default();
        ollama.push_delta(&json!({"message":{"tool_calls":[{"function":{"name":"read","arguments":{"path":"pipeline.py","start":1,"end":30}}}]}}));
        let ollama_calls = ollama.finish();
        assert_eq!(ollama_calls.len(), 1);
        assert_eq!(ollama_calls[0].name, "read");
        assert!(ollama_calls[0].arguments.contains("pipeline.py"));
        let fences = calls_as_fences(&ollama_calls);
        assert!(fences.contains("```read"));
        assert!(fences.contains("pipeline.py:1-30"));
        assert_eq!(calls[0].name, "read_range");
        assert!(!call_ready(&calls[0]));
    }

    #[test]
    fn completion_cap_uses_the_rest_of_the_window() {
        assert_eq!(completion_cap(52224, 2679), 49545);
        assert_eq!(completion_cap(8192, 9000), 256);
    }

    #[test]
    fn budget_reserves_completion_and_uses_three_chars() {
        assert_eq!(prompt_chars(8192, None), (8192 - 2048) * 3);
        assert_eq!(effective_window("coder", Some(4096), Some(52224)), 4096);
        assert_eq!(effective_window("coder", Some(60000), None), 60000);
        assert_eq!(effective_window("coder", None, None), 8192);
        assert_eq!(effective_window("gemini-4", None, None), 65536);
    }

    #[test]
    fn eviction_keeps_tool_call_ids() {
        let mut turns = vec![
            crate::models::ChatTurn::plain("user", "read it"),
            crate::models::ChatTurn {
                role: "assistant".into(),
                text: String::new(),
                attachments: vec![],
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read_range".into(),
                    arguments: "{\"path\":\"a.rs\"}".into(),
                }],
                tool_call_id: String::new(),
            },
            crate::models::ChatTurn {
                role: "tool".into(),
                text: "x".repeat(80),
                attachments: vec![],
                tool_calls: vec![],
                tool_call_id: "c1".into(),
            },
            crate::models::ChatTurn {
                role: "assistant".into(),
                text: String::new(),
                attachments: vec![],
                tool_calls: vec![ToolCall {
                    id: "c2".into(),
                    name: "exec".into(),
                    arguments: "{\"command\":\"uname -a\"}".into(),
                }],
                tool_call_id: String::new(),
            },
            crate::models::ChatTurn {
                role: "tool".into(),
                text: "exit 0\nLinux board\n".into(),
                attachments: vec![],
                tool_calls: vec![],
                tool_call_id: "c2".into(),
            },
        ];
        evict_flight(&mut turns, 80);
        assert!(turns
            .iter()
            .any(|turn| turn.text.contains("evicted") || turn.text.contains("tool digest")));
        assert!(turns
            .iter()
            .any(|turn| turn.tool_call_id == "c2" && turn.text.contains("Linux board")));
        assert!(!turns.iter().any(|turn| turn.tool_call_id == "c1"));
    }

    #[test]
    fn eviction_keeps_the_newest_exec_body() {
        let mut turns = vec![
            crate::models::ChatTurn::plain("user", "probe"),
            crate::models::ChatTurn {
                role: "assistant".into(),
                text: String::new(),
                attachments: vec![],
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "exec".into(),
                    arguments: "{\"command\":\"uname -a\"}".into(),
                }],
                tool_call_id: String::new(),
            },
            crate::models::ChatTurn {
                role: "tool".into(),
                text: "exit 0\nLinux board 4.9.11\n".into(),
                attachments: vec![],
                tool_calls: vec![],
                tool_call_id: "c1".into(),
            },
        ];
        evict_flight(&mut turns, 8);
        assert!(turns
            .iter()
            .any(|turn| turn.tool_call_id == "c1" && turn.text.contains("Linux board")));
        assert!(!turns.iter().any(|turn| turn.text.starts_with("evicted")));
    }

    #[test]
    fn fence_cache_expires_and_a_generation_bump_clears_it() {
        let cache = CapabilityCache::default();
        cache.put("p", "m", "openai", ToolMode::Fence);
        assert_eq!(
            cache.get("p", "m", "openai", Duration::from_secs(300)),
            ToolMode::Fence
        );
        cache.bump();
        assert_eq!(
            cache.get("p", "m", "openai", Duration::from_secs(300)),
            ToolMode::Unknown
        );
    }

    #[test]
    fn ledger_refuses_a_repeated_read() {
        let mut ledger = ToolLedger::default();
        assert!(ledger.peek("read", "src/browse.rs:1-4").is_none());
        ledger.remember("read", "src/browse.rs:1-4", "body");
        let again = ledger.peek("read", "src/browse.rs:1-4").unwrap();
        assert!(again.contains("already read"));
        assert!(again.contains("lines 1-4"));
    }

    #[test]
    fn ledger_returns_the_previous_exec_body() {
        let mut ledger = ToolLedger::default();
        let command = "ssh -o ConnectTimeout=10 board 'uname -a; echo ---; cat /etc/os-release'";
        let body = "exit 0\nLinux board 4.9.11\n";
        assert!(ledger.peek("exec", command).is_none());
        ledger.remember("exec", command, body);
        let again = ledger.peek("exec", command).unwrap();
        assert_eq!(again, body);
        assert!(!again.contains("lines 0-0"));
        assert!(!again.contains("already read"));
    }

    #[test]
    fn unknown_tool_is_not_reported_as_malformed_json() {
        let session = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("coder"),
            true,
            true,
            &["python3".into(), "sh".into()],
            true,
        );
        let unknown = ToolCall {
            id: "c1".into(),
            name: "nope".into(),
            arguments: "{}".into(),
        };
        assert!(matches!(
            classify_call(&unknown, &session),
            CallIssue::Unavailable(_)
        ));
        let bad = ToolCall {
            id: "c2".into(),
            name: "read_range".into(),
            arguments: "{".into(),
        };
        assert_eq!(classify_call(&bad, &session), CallIssue::Malformed);
        let bash = ToolCall {
            id: "c3".into(),
            name: "bash".into(),
            arguments: "{\"command\":\"true\"}".into(),
        };
        assert_eq!(classify_call(&bash, &session), CallIssue::Ready);
        assert_eq!(canonical_name("otsn"), "run_script");
        assert_eq!(canonical_name("sh"), "exec");
    }

    #[test]
    fn access_matrix_defaults_local_tools_on_and_cloud_off() {
        assert!(sandbox_tools_on(ProviderClass::NodeLocal, None, true));
        assert!(!sandbox_tools_on(ProviderClass::NodeLocal, None, false));
        assert!(!sandbox_tools_on(
            ProviderClass::NodeLocal,
            Some(false),
            true
        ));
        assert!(sandbox_tools_on(ProviderClass::MeshPeer, None, true));
        assert!(!sandbox_tools_on(ProviderClass::Cloud, None, true));
        assert!(sandbox_tools_on(ProviderClass::Cloud, Some(true), false));
        let local = session_tools(
            ProviderClass::NodeLocal,
            "private",
            None,
            true,
            false,
            &["sh".into()],
            true,
        );
        assert!(local.allow_net);
        let cloud = session_tools(
            ProviderClass::Cloud,
            "private",
            None,
            true,
            false,
            &["sh".into()],
            true,
        );
        assert!(!cloud.allow_net);
        let local = session_tools(
            ProviderClass::NodeLocal,
            "shared",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(local.enabled.iter().any(|name| name == "exec"));
        assert!(local.enabled.iter().any(|name| name == "run_script"));
        let reviewer = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("reviewer"),
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(reviewer.enabled.iter().any(|name| name == "check"));
        assert!(reviewer.enabled.iter().any(|name| name == "exec"));
        assert!(reviewer.enabled.iter().any(|name| name == "run_script"));
        let cloud = session_tools(
            ProviderClass::Cloud,
            "private",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            false,
        );
        assert!(!cloud.enabled.iter().any(|name| name == "check"));
        assert!(!cloud.enabled.iter().any(|name| name == "exec"));
        let cloud_on = session_tools(
            ProviderClass::Cloud,
            "private",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(cloud_on.enabled.iter().any(|name| name == "check"));
        assert!(cloud_on.enabled.iter().any(|name| name == "exec"));
        let mut know = session_tools(
            ProviderClass::Cloud,
            "private",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            false,
        );
        enable_knowledge_tools(
            &mut know,
            "secret",
            "private",
            Some("coder"),
            ProviderClass::Cloud,
            true,
        );
        assert!(!know.enabled.iter().any(|name| name == "knowledge_search"));
        assert!(!know.enabled.iter().any(|name| name == "propose_knowledge"));
        let mut debate = session_tools(
            ProviderClass::NodeLocal,
            "public",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            true,
        );
        enable_knowledge_tools(
            &mut debate,
            "free/lounge",
            "public",
            Some("coder"),
            ProviderClass::NodeLocal,
            true,
        );
        assert!(!debate.enabled.iter().any(|name| name == "knowledge_search"));
        let mut open = session_tools(
            ProviderClass::NodeLocal,
            "public",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            true,
        );
        enable_knowledge_tools(
            &mut open,
            "general",
            "public",
            Some("coder"),
            ProviderClass::NodeLocal,
            true,
        );
        assert!(open.enabled.iter().any(|name| name == "knowledge_search"));
        assert!(open.enabled.iter().any(|name| name == "propose_knowledge"));
        let mut hub = session_tools(
            ProviderClass::NodeLocal,
            "public",
            Some("hub"),
            true,
            true,
            &["sh".into()],
            true,
        );
        enable_knowledge_tools(
            &mut hub,
            "general",
            "public",
            Some("hub"),
            ProviderClass::NodeLocal,
            true,
        );
        assert!(hub.enabled.iter().any(|name| name == "knowledge_search"));
        assert!(!hub.enabled.iter().any(|name| name == "propose_knowledge"));
        assert!(hub.enabled.iter().any(|name| name == "check"));
        assert!(hub.enabled.iter().any(|name| name == "exec"));
        let mut cloud_public = session_tools(
            ProviderClass::Cloud,
            "public",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            false,
        );
        enable_knowledge_tools(
            &mut cloud_public,
            "general",
            "public",
            Some("coder"),
            ProviderClass::Cloud,
            true,
        );
        assert!(cloud_public
            .enabled
            .iter()
            .any(|name| name == "knowledge_search"));
        assert!(cloud_public
            .enabled
            .iter()
            .any(|name| name == "propose_knowledge"));
        let plain = session_tools(
            ProviderClass::NodeLocal,
            "public",
            None,
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(plain.enabled.iter().any(|name| name == "check"));
        assert!(plain.enabled.iter().any(|name| name == "exec"));
        let peer = session_tools(
            ProviderClass::MeshPeer,
            "public",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(peer.enabled.iter().any(|name| name == "check"));
        assert!(peer.enabled.iter().any(|name| name == "exec"));
        assert!(peer.enabled.iter().any(|name| name == "run_script"));
        let public_cloud = session_tools(
            ProviderClass::Cloud,
            "public",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            false,
        );
        assert!(!public_cloud.enabled.iter().any(|name| name == "check"));
        assert!(!public_cloud.enabled.iter().any(|name| name == "exec"));
        let hub = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("hub"),
            true,
            true,
            &["sh".into()],
            true,
        );
        assert!(hub.enabled.iter().any(|name| name == "check"));
        let tools_off = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("coder"),
            true,
            true,
            &["sh".into()],
            false,
        );
        assert!(!tools_off.enabled.iter().any(|name| name == "check"));
        assert!(!tools_off.enabled.iter().any(|name| name == "exec"));
        let no_sandbox = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("coder"),
            false,
            true,
            &["sh".into()],
            true,
        );
        assert!(!no_sandbox.enabled.iter().any(|name| name == "exec"));
        let no_verify = session_tools(
            ProviderClass::NodeLocal,
            "private",
            Some("reviewer"),
            true,
            false,
            &["sh".into()],
            true,
        );
        assert!(!no_verify.enabled.iter().any(|name| name == "check"));
        let missing = ToolCall {
            id: "c4".into(),
            name: "check".into(),
            arguments: "{}".into(),
        };
        match classify_call(&missing, &no_verify) {
            CallIssue::Unavailable(reason) => {
                assert!(reason.contains("git.verify_command is not configured"));
            }
            other => panic!("expected unavailable check, got {other:?}"),
        }
        assert!(local.enabled.iter().any(|name| name == "list_files"));
        assert!(local.enabled.iter().any(|name| name == "git_diff"));
        assert!(reviewer.enabled.iter().any(|name| name == "run_script"));
    }
}
