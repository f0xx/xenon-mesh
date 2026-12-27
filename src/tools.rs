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

pub fn openai_tools() -> Value {
    json!([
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
            })
        ),
        tool(
            "symbol_search",
            "Find a symbol or path in the IR index.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            })
        ),
        tool(
            "text_search",
            "Case-insensitive text search. Hits are exact lines.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            })
        ),
        tool(
            "semantic_search",
            "Nearest code chunks. These are not definitions.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            })
        ),
        tool(
            "web",
            "Search the web.",
            json!({
                "type": "object",
                "properties": {"query": {"type": "string"}},
                "required": ["query"]
            })
        ),
        tool(
            "fetch",
            "Fetch one URL.",
            json!({
                "type": "object",
                "properties": {"url": {"type": "string"}},
                "required": ["url"]
            })
        )
    ])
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
    let kind = match call.name.as_str() {
        "read_range" | "read" => "read",
        "text_search" | "grep" => "grep",
        "symbol_search" => "symbol",
        "semantic_search" | "rag" | "search_code" => "rag",
        "web" => "web",
        "fetch" => "fetch",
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
    } else {
        args.get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    if query.trim().is_empty() {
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
}

#[derive(Default)]
pub struct ToolLedger {
    pub seen: Vec<LedgerRow>,
}

impl ToolLedger {
    pub fn peek(&self, tool: &str, query: &str) -> Option<String> {
        let (path, start, end) = split_query(query);
        self.seen
            .iter()
            .find(|row| {
                row.tool == tool && row.path == path && row.start == start && row.end == end
            })
            .map(|row| {
                format!(
                    "already read in this turn, hash {}, lines {}-{}",
                    row.content_hash, row.start, row.end
                )
            })
    }

    pub fn remember(&mut self, tool: &str, query: &str, body: &str) {
        if self.peek(tool, query).is_some() {
            return;
        }
        let (path, start, end) = split_query(query);
        self.seen.push(LedgerRow {
            tool: tool.into(),
            path,
            start,
            end,
            content_hash: format!("{:x}", md5_like(body)),
        });
    }
}

fn split_query(query: &str) -> (String, u32, u32) {
    if let Ok((path, range)) = crate::browse::parse_read_spec(query) {
        let (start, end) = range.map(|(a, b)| (a as u32, b as u32)).unwrap_or((0, 0));
        (path, start, end)
    } else {
        (query.to_string(), 0, 0)
    }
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
pub fn evict_flight(turns: &mut Vec<crate::models::ChatTurn>, budget: usize) {
    let mut digest = String::new();
    while flight_len(turns) > budget {
        let Some(start) = turns.iter().position(|turn| !turn.tool_calls.is_empty()) else {
            break;
        };
        let ids: Vec<String> = turns
            .get(start)
            .map(|turn| turn.tool_calls.iter().map(|call| call.id.clone()).collect())
            .unwrap_or_default();
        let mut end = start + 1;
        while end < turns.len() && turns.get(end).is_some_and(|turn| turn.role == "tool") {
            end += 1;
        }
        let already_stub =
            turns.get(start + 1..end).unwrap_or(&[]).iter().all(|turn| {
                turn.text.starts_with("already read") || turn.text.starts_with("evicted")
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
        ];
        evict_flight(&mut turns, 80);
        assert!(turns
            .iter()
            .any(|turn| turn.tool_call_id == "c1" || turn.tool_calls.iter().any(|c| c.id == "c1")));
        assert!(turns
            .iter()
            .any(|turn| turn.text.contains("evicted") || turn.text.contains("tool digest")));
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
    }
}
