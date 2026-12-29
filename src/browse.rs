//! Page fetch and web search used as model tools.
//!
//! Nodes ask the hub to perform the HTTP call. The lookup itself is a plain
//! client: DuckDuckGo's HTML results for a query, and a stripped page for a
//! URL. A model asks by ending its reply with a `web` or `fetch` fence.

use anyhow::{bail, Result};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lookup {
    pub kind: String,
    pub query: String,
}

pub fn urls_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        if !text.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = crate::text::from(text, i);
        let matched = rest.starts_with("https://") || rest.starts_with("http://");
        if matched {
            let end = rest
                .find(|c: char| c.is_whitespace() || "<>\"')".contains(c))
                .map(|n| i + n)
                .unwrap_or(text.len());
            let url = crate::text::between(text, i, end)
                .trim_end_matches('.')
                .to_string();
            if url.len() > 8 && !out.contains(&url) {
                out.push(url);
            }
            if out.len() >= 2 {
                break;
            }
            i = end.max(i + 1);
        } else {
            i += rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        }
    }
    out
}

/// A question that needs the tree, not a general chat reply.
pub fn wants_code(question: &str) -> bool {
    let q = question.to_ascii_lowercase();
    [
        "patch",
        "diff",
        "implement",
        "fix",
        "review",
        "refactor",
        "bug",
        "function",
        "where is",
        "how does",
        "source",
        "crate",
        "module",
        "compile",
        "build",
    ]
    .iter()
    .any(|word| q.contains(word))
        || question.contains('/')
        || question.contains(".rs")
        || question.contains(".c")
        || question.contains(".h")
        || question.contains(".py")
        || question.contains(".go")
}

/// When a coding reply never asks for a file and never offers a diff, open
/// the tree once. A path in the question is a read. Otherwise the longest
/// identifier is a grep.
pub fn forced_lookup(question: &str, reply: &str) -> Option<Lookup> {
    if !wants_code(question) || reply.contains("```diff") {
        return None;
    }
    let (_, asked) = take_requests(reply);
    if !asked.is_empty() {
        return None;
    }
    for raw in question.split_whitespace() {
        let token = raw.trim_matches(|c: char| "`,.;:()[]<>\"'".contains(c));
        if token.contains("://") || token.len() < 4 {
            continue;
        }
        let looks_like_path = token.contains('/')
            || token.ends_with(".rs")
            || token.ends_with(".c")
            || token.ends_with(".h")
            || token.ends_with(".py")
            || token.ends_with(".go")
            || token.ends_with(".toml");
        if looks_like_path {
            return Some(Lookup {
                kind: "read".into(),
                query: token.chars().take(300).collect(),
            });
        }
    }
    let mut best = String::new();
    for token in crate::retrieve::tokens(question) {
        if token.len() >= 5 && token.len() > best.len() {
            best = token;
        }
    }
    if best.is_empty() {
        return None;
    }
    Some(Lookup {
        kind: "grep".into(),
        query: best,
    })
}

/// Split lookup fences out of a reply. The fences are not part of the text
/// that is shown after the lookup runs.
pub fn take_requests(text: &str) -> (String, Vec<Lookup>) {
    let mut kept = String::new();
    let mut tools = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        kept.push_str(crate::text::until(rest, start));
        let after = crate::text::from(rest, start + 3);
        let lang_end = after.find('\n').unwrap_or(after.len());
        let lang_owned = crate::text::until(after, lang_end)
            .trim()
            .trim_end_matches('`')
            .trim()
            .to_string();
        let lang_full = lang_owned.as_str();
        let first = lang_full.split_whitespace().next().unwrap_or(lang_full);
        let lang = if first == "run_script" || first == "otsn" {
            first
        } else {
            lang_full
        };
        let body_from = if crate::text::until(after, lang_end).contains('\n') {
            lang_end + 1
        } else {
            lang_end
        };
        let body = crate::text::from(after, body_from);
        let close = body.find("```");
        let (inside, next) = match close {
            Some(pos) => (
                crate::text::until(body, pos),
                crate::text::from(body, pos + 3),
            ),
            None => (body, ""),
        };
        if let Some(found) = loose_tools(lang, inside) {
            if !found.is_empty() {
                tools.extend(found);
                rest = next;
                continue;
            }
        }
        match lang {
            "web" | "search" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "web".into(),
                        query: query.chars().take(300).collect(),
                    });
                }
            }
            "fetch" | "url" => {
                let query = inside.trim();
                if query.starts_with("http://") || query.starts_with("https://") {
                    tools.push(Lookup {
                        kind: "fetch".into(),
                        query: query.chars().take(500).collect(),
                    });
                } else {
                    kept.push_str("```");
                    kept.push_str(lang);
                    kept.push('\n');
                    kept.push_str(inside);
                    kept.push_str("```");
                }
            }
            "read" | "file" => {
                for line in inside
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(3)
                {
                    tools.push(Lookup {
                        kind: "read".into(),
                        query: line.chars().take(300).collect(),
                    });
                }
            }
            "agent" | "delegate" => {
                let query = inside.trim();
                if crate::orchestrate::parse_agent_task(query).is_some() {
                    tools.push(Lookup {
                        kind: "agent".into(),
                        query: query.chars().take(2_200).collect(),
                    });
                } else {
                    kept.push_str("```");
                    kept.push_str(lang);
                    kept.push('\n');
                    kept.push_str(inside);
                    if close.is_some() {
                        kept.push_str("```");
                    }
                }
            }
            "grep" | "find" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "grep".into(),
                        query: query.chars().take(200).collect(),
                    });
                }
            }
            "rag" | "search_code" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "rag".into(),
                        query: query.chars().take(300).collect(),
                    });
                }
            }
            "list_files" => {
                tools.push(Lookup {
                    kind: "list_files".into(),
                    query: inside.trim().chars().take(300).collect(),
                });
            }
            "git_diff" => {
                tools.push(Lookup {
                    kind: "git_diff".into(),
                    query: inside.trim().chars().take(300).collect(),
                });
            }
            "check" => {
                tools.push(Lookup {
                    kind: "check".into(),
                    query: "check".into(),
                });
            }
            "exec" | "bash" | "sh" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "exec".into(),
                        query: query.chars().take(4_000).collect(),
                    });
                }
            }
            "run_script" | "otsn" => {
                tools.push(script_lookup(lang_full, inside));
            }
            "knowledge_search" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "knowledge_search".into(),
                        query: query.chars().take(2_000).collect(),
                    });
                }
            }
            "propose_knowledge" => {
                let query = inside.trim();
                if !query.is_empty() {
                    tools.push(Lookup {
                        kind: "propose_knowledge".into(),
                        query: query.chars().take(8_000).collect(),
                    });
                }
            }
            _ => {
                kept.push_str("```");
                kept.push_str(lang);
                if body_from > lang_end {
                    kept.push('\n');
                }
                kept.push_str(inside);
                if close.is_some() {
                    kept.push_str("```");
                }
            }
        }
        rest = next;
    }
    kept.push_str(rest);
    tools.extend(bracket_tools(&kept));
    let (without_xml, xml) = take_xml_tools(&kept);
    if !xml.is_empty() {
        kept = without_xml;
        tools.extend(xml);
    }
    if tools.len() > 8 {
        tools.truncate(8);
    }
    (kept.trim().to_string(), tools)
}

/// XML tool calls some models emit instead of a fence or native `tool_calls`.
/// The seq-39 shape is `<tool_call><function=list_files><parameter=path>.`.
fn take_xml_tools(text: &str) -> (String, Vec<Lookup>) {
    let mut kept = String::new();
    let mut tools = Vec::new();
    let mut rest = text;
    while tools.len() < 8 {
        let next = ["<tool_call>", "<function=", "<function "]
            .iter()
            .filter_map(|tag| rest.find(tag).map(|at| (at, *tag)))
            .min_by_key(|(at, _)| *at);
        let Some((start, _)) = next else {
            break;
        };
        kept.push_str(crate::text::until(rest, start));
        let slice = crate::text::from(rest, start);
        let (consumed, lookup) = parse_xml_tool(slice);
        if consumed == 0 {
            kept.push_str(crate::text::until(slice, 1));
            rest = crate::text::from(slice, 1);
            continue;
        }
        if let Some(lookup) = lookup {
            tools.push(lookup);
        } else {
            kept.push_str(crate::text::until(slice, consumed));
        }
        rest = crate::text::from(slice, consumed);
    }
    kept.push_str(rest);
    (kept, tools)
}

fn parse_xml_tool(slice: &str) -> (usize, Option<Lookup>) {
    if slice.starts_with("<tool_call>") {
        let body_at = "<tool_call>".len();
        let body = crate::text::from(slice, body_at);
        let Some(end) = body.find("</tool_call>") else {
            return (0, None);
        };
        let inner = crate::text::until(body, end).trim();
        let consumed = body_at + end + "</tool_call>".len();
        return (consumed, xml_lookup(inner));
    }
    let Some(fn_end) = slice.find("</function>") else {
        return (0, None);
    };
    let consumed = fn_end + "</function>".len();
    (consumed, xml_lookup(crate::text::until(slice, consumed)))
}

fn xml_lookup(inner: &str) -> Option<Lookup> {
    let trimmed = inner.trim();
    if trimmed.starts_with('{') {
        return xml_json_lookup(trimmed);
    }
    let name = xml_function_name(trimmed)?;
    let mut params = xml_parameters(trimmed);
    if (name == "grep" || name == "find" || name == "text_search")
        && !params.iter().any(|(key, _)| key == "query")
    {
        if let Some((_, value)) = params
            .iter()
            .find(|(key, _)| key == "substring" || key == "pattern" || key == "text")
        {
            params.push(("query".into(), value.clone()));
        }
    }
    lookup_from_xml(&name, &params)
}

fn xml_json_lookup(raw: &str) -> Option<Lookup> {
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let name = value
        .get("name")
        .or_else(|| value.get("function"))
        .and_then(|item| item.as_str())
        .unwrap_or("")
        .to_string();
    let args = value
        .get("arguments")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let args = if let Some(text) = args.as_str() {
        serde_json::from_str(text).unwrap_or(serde_json::Value::Null)
    } else {
        args
    };
    let mut params = Vec::new();
    if let Some(map) = args.as_object() {
        for (key, item) in map {
            let text = item
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| item.to_string());
            params.push((key.clone(), text));
        }
    }
    lookup_from_xml(&name, &params)
}

fn xml_function_name(inner: &str) -> Option<String> {
    if let Some(at) = inner.find("<function=") {
        let rest = crate::text::from(inner, at + "<function=".len());
        let end = rest.find('>')?;
        let name = crate::text::until(rest, end)
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        if name.is_empty() {
            None
        } else {
            Some(name)
        }
    } else if let Some(at) = inner.find("<function ") {
        let rest = crate::text::from(inner, at);
        let end = rest.find('>')?;
        let tag = crate::text::until(rest, end);
        xml_attr(tag, "name")
    } else {
        None
    }
}

fn xml_parameters(inner: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = inner;
    while let Some(at) = rest.find("<parameter") {
        let slice = crate::text::from(rest, at);
        let Some(tag_end) = slice.find('>') else {
            break;
        };
        let tag = crate::text::until(slice, tag_end);
        let name = if let Some(raw) = tag.strip_prefix("<parameter=") {
            raw.trim().trim_matches('"').trim_matches('\'').to_string()
        } else {
            xml_attr(tag, "name").unwrap_or_default()
        };
        let body = crate::text::from(slice, tag_end + 1);
        let (value, next) = if let Some(close) = body.find("</parameter>") {
            (
                crate::text::until(body, close).trim().to_string(),
                crate::text::from(body, close + "</parameter>".len()),
            )
        } else {
            (body.trim().to_string(), "")
        };
        if !name.is_empty() {
            out.push((name, value));
        }
        rest = next;
    }
    out
}

fn xml_attr(tag: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=");
    let at = tag.find(&needle)?;
    let rest = crate::text::from(tag, at + needle.len()).trim();
    let quote = rest.chars().next()?;
    if quote == '"' || quote == '\'' {
        let body = crate::text::from(rest, quote.len_utf8());
        let end = body.find(quote)?;
        Some(crate::text::until(body, end).to_string())
    } else {
        let end = rest
            .find(|ch: char| ch.is_whitespace() || ch == '>')
            .unwrap_or(rest.len());
        Some(crate::text::until(rest, end).to_string())
    }
}

fn lookup_from_xml(name: &str, params: &[(String, String)]) -> Option<Lookup> {
    let raw = name.trim();
    let canon = crate::tools::canonical_name(raw);
    let kind = match canon {
        "read_range" => "read",
        "text_search" => "grep",
        "semantic_search" => "rag",
        "web" => "web",
        "fetch" => "fetch",
        "agent" => "agent",
        "list_files" => "list_files",
        "git_diff" => "git_diff",
        "check" => "check",
        "exec" => "exec",
        "run_script" => "run_script",
        "branch" => "branch",
        "symbol_search" => "symbol",
        _ => return None,
    };
    let get = |keys: &[&str]| {
        keys.iter().find_map(|key| {
            params
                .iter()
                .find(|(have, _)| have == key)
                .map(|(_, value)| value.trim().to_string())
        })
    };
    let query = match kind {
        "read" => {
            let path = get(&["path", "file", "query"]).unwrap_or_default();
            let start = get(&["start"]).unwrap_or_default();
            let end = get(&["end"]).unwrap_or_default();
            if !start.is_empty() && !end.is_empty() {
                format!("{path}:{start}-{end}")
            } else {
                path
            }
        }
        "grep" | "symbol" | "rag" | "web" => {
            get(&["query", "substring", "pattern", "text", "path"]).unwrap_or_default()
        }
        "fetch" => get(&["url", "query"]).unwrap_or_default(),
        "agent" => get(&["task", "query", "prompt"]).unwrap_or_default(),
        "exec" => get(&["command", "query"]).unwrap_or_default(),
        "run_script" => {
            let code = get(&["code", "query"]).unwrap_or_default();
            let interpreter = get(&["interpreter"]).unwrap_or_default();
            serde_json::json!({"interpreter": interpreter, "code": code}).to_string()
        }
        "check" => "check".into(),
        "list_files" | "git_diff" | "branch" => get(&["path", "query", "name"]).unwrap_or_default(),
        _ => String::new(),
    };
    if query.is_empty() && !matches!(kind, "list_files" | "git_diff" | "check") {
        return None;
    }
    Some(Lookup {
        kind: kind.into(),
        query: query.chars().take(4_000).collect(),
    })
}

/// Raw XML tool blocks, for lifting a call that stayed in the thought.
pub fn xml_tool_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = ["<tool_call>", "<function="]
        .iter()
        .filter_map(|tag| rest.find(tag))
        .min()
    {
        let slice = crate::text::from(rest, start);
        let (consumed, lookup) = parse_xml_tool(slice);
        if consumed == 0 {
            rest = crate::text::from(slice, 1);
            continue;
        }
        if lookup.is_some() {
            out.push_str(crate::text::until(slice, consumed));
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        rest = crate::text::from(slice, consumed);
    }
    out
}

fn script_lookup(lang: &str, inside: &str) -> Lookup {
    let mut interpreter = "";
    for part in lang.split_whitespace().skip(1) {
        if let Some(value) = part.strip_prefix("interpreter=") {
            interpreter = value;
        }
    }
    Lookup {
        kind: "run_script".into(),
        query: serde_json::json!({"interpreter": interpreter, "code": inside}).to_string(),
    }
}

/// A fence info line such as `read with build.sh` is a tool. A normal code
/// fence is not.
fn loose_tools(lang: &str, inside: &str) -> Option<Vec<Lookup>> {
    let raw = lang.trim();
    let lower = raw.to_ascii_lowercase();
    let (kind, inline) = if let Some(rest) = peel(&lower, raw, "read") {
        ("read", rest)
    } else if let Some(rest) = peel(&lower, raw, "file") {
        ("read", rest)
    } else if let Some(rest) = peel(&lower, raw, "grep") {
        ("grep", rest)
    } else if let Some(rest) = peel(&lower, raw, "find") {
        ("grep", rest)
    } else {
        let rest = peel(&lower, raw, "branch")?;
        ("branch", rest)
    };
    let source = clean_query(if inside.trim().is_empty() {
        inline.as_str()
    } else {
        inside.trim()
    });
    let mut out = Vec::new();
    if kind == "read" {
        for line in source
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(3)
        {
            if tool_query_ok(kind, line) {
                out.push(Lookup {
                    kind: kind.into(),
                    query: line.chars().take(300).collect(),
                });
            }
        }
    } else if tool_query_ok(kind, source.trim()) {
        out.push(Lookup {
            kind: kind.into(),
            query: source.trim().chars().take(300).collect(),
        });
    }
    Some(out)
}

fn clean_query(query: &str) -> String {
    query.trim().trim_matches('`').trim().to_string()
}

/// Models sometimes emit `[read:` / `path:` instead of a fence.
fn bracket_tools(text: &str) -> Vec<Lookup> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let lower = lines[i].trim().to_ascii_lowercase();
        let kind = if lower.starts_with("[read") {
            "read"
        } else if lower.starts_with("[grep") || lower.starts_with("[find") {
            "grep"
        } else {
            i += 1;
            continue;
        };
        let mut query = String::new();
        let inline = lines[i]
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        let inline_lower = inline.to_ascii_lowercase();
        if let Some(pos) = inline_lower.find("path:") {
            query = crate::text::from(inline, pos + 5)
                .trim()
                .trim_end_matches(']')
                .trim()
                .to_string();
        } else if kind == "grep" {
            query = inline
                .split_once(':')
                .map(|(_, rest)| rest)
                .unwrap_or("")
                .trim()
                .trim_end_matches(']')
                .trim()
                .to_string();
        }
        let mut j = i + 1;
        while query.is_empty() && j < lines.len() && j < i + 4 {
            let row = lines[j].trim();
            let row_lower = row.to_ascii_lowercase();
            if let Some(rest) = row_lower.strip_prefix("path:") {
                let raw = crate::text::from(row, row.len().saturating_sub(rest.len()));
                query = raw.trim().trim_end_matches(']').trim().to_string();
                break;
            }
            if row == "]" {
                break;
            }
            j += 1;
        }
        let query = clean_query(&query);
        if tool_query_ok(kind, &query) {
            out.push(Lookup {
                kind: kind.into(),
                query: query.chars().take(300).collect(),
            });
        }
        i = j.max(i + 1);
    }
    out
}

fn peel(lower: &str, raw: &str, name: &str) -> Option<String> {
    if lower == name {
        return Some(String::new());
    }
    let pref = format!("{name} ");
    if !lower.starts_with(&pref) && !lower.starts_with(&format!("{name}:")) {
        return None;
    }
    let mut rest = crate::text::from(raw, name.len()).trim();
    if let Some(tail) = rest.strip_prefix(':') {
        rest = tail.trim();
    }
    if rest.len() >= 5 && crate::text::until(rest, 5).eq_ignore_ascii_case("with ") {
        rest = crate::text::from(rest, 5).trim();
    }
    Some(rest.to_string())
}

fn tool_query_ok(kind: &str, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() || query.contains("```") || query.to_ascii_lowercase().contains("fence") {
        return false;
    }
    match kind {
        "read" => {
            query.len() >= 3 && !query.contains(' ') && (query.contains('/') || query.contains('.'))
        }
        "grep" => query.len() >= 2 && query.len() <= 80,
        "branch" => branch_name_ok(query),
        _ => false,
    }
}

pub fn branch_name_ok(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('-')
        && !name.contains("..")
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._/-".contains(c))
}

/// The reply is only a tool request, or it copied the fence instruction.
pub fn answer_is_stub(text: &str) -> bool {
    let (clean, tools) = take_requests(text);
    if clean.to_ascii_lowercase().contains("fences and stop") && clean.len() < 240 {
        return true;
    }
    clean.trim().is_empty() && !tools.is_empty()
}

/// The lookup budget is spent and the model still has not written the answer.
pub fn answer_unfinished_lookup(text: &str, native_calls: bool) -> bool {
    if native_calls {
        return true;
    }
    let (clean, tools) = take_requests(text);
    !tools.is_empty() || clean.trim().is_empty() || answer_continues_lookup(text)
}

/// A short reply that says the lookup will continue, with no tool request.
/// After a tool round this is not a finished answer.
pub fn answer_continues_lookup(text: &str) -> bool {
    let (clean, tools) = take_requests(text);
    if !tools.is_empty() {
        return false;
    }
    let clean = clean.trim();
    if clean.is_empty() || clean.chars().count() > 280 || clean.contains("```diff") {
        return false;
    }
    let low = clean.to_lowercase();
    const CUES: &[&str] = &[
        "продолжу",
        "продолж",
        "чтение остальных",
        "continue reading",
        "keep reading",
        "read the remaining",
        "read more files",
        "reading the remaining",
        "i'll continue",
        "i will continue",
        "still need to read",
        "need to read more",
        "need the file reads",
    ];
    CUES.iter().any(|cue| low.contains(cue))
}

/// Tool fences buried in a reasoning trace. The visible reply often omits them.
pub fn tool_fence_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("```") {
        let after = crate::text::from(rest, start + 3);
        let lang_end = after.find('\n').unwrap_or(after.len());
        let lang = crate::text::until(after, lang_end)
            .trim()
            .to_ascii_lowercase();
        let first = lang.split_whitespace().next().unwrap_or("");
        let keep = matches!(
            first,
            "read"
                | "file"
                | "grep"
                | "find"
                | "web"
                | "search"
                | "fetch"
                | "url"
                | "agent"
                | "delegate"
                | "rag"
                | "search_code"
                | "list_files"
                | "git_diff"
                | "check"
                | "exec"
                | "bash"
                | "sh"
                | "run_script"
                | "otsn"
                | "branch"
                | "knowledge_search"
                | "propose_knowledge"
        );
        let body_from = if crate::text::until(after, lang_end).contains('\n') {
            lang_end + 1
        } else {
            lang_end
        };
        let body = crate::text::from(after, body_from);
        let Some(close) = body.find("```") else {
            break;
        };
        let next = crate::text::from(body, close + 3);
        if keep {
            let block_end = rest.len() - next.len();
            out.push_str(crate::text::between(rest, start, block_end));
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
        rest = next;
    }
    out
}

pub async fn search(query: &str, searx_url: &str) -> Result<String> {
    let base = searx_url.trim().trim_end_matches('/');
    if !base.is_empty() {
        let url = format!(
            "{base}/search?q={}&format=json&categories=general",
            urlencoding_min(query)
        );
        if let Ok(body) = http_get(&url).await {
            if let Some(text) = searx_snippets(&body) {
                return Ok(text);
            }
        }
    }
    let url = format!(
        "https://html.duckduckgo.com/html/?q={}",
        urlencoding_min(query)
    );
    let html = http_get(&url).await?;
    Ok(snippets(&html))
}

fn searx_snippets(body: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    let results = v.get("results")?.as_array()?;
    let mut out = String::new();
    for item in results.iter().take(5) {
        let title = item.get("title").and_then(|t| t.as_str()).unwrap_or("");
        let url = item.get("url").and_then(|t| t.as_str()).unwrap_or("");
        let content = item.get("content").and_then(|t| t.as_str()).unwrap_or("");
        if title.is_empty() && url.is_empty() {
            continue;
        }
        out.push_str(&format!("- {title}\n  {url}\n  {content}\n"));
    }
    if out.is_empty() {
        None
    } else {
        Some(clip(&out, 4_000))
    }
}

pub async fn fetch_page(url: &str) -> Result<String> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("only http(s) pages can be fetched");
    }
    let html = http_get(url).await?;
    let text = strip_html(&html);
    if text.trim().is_empty() {
        bail!("page had no readable text");
    }
    Ok(clip(&text, 8_000))
}

/// A repository read request. `..`, absolute paths, and backslashes are refused.
pub fn parse_read_spec(spec: &str) -> Result<(String, Option<(usize, usize)>)> {
    let trimmed = spec.trim().trim_start_matches("./");
    if trimmed.is_empty() {
        bail!("empty file path");
    }
    let (path, range) = if let Some((path, range)) = trimmed.rsplit_once(':') {
        if let Some((a, b)) = range.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.trim().parse::<usize>(), b.trim().parse::<usize>()) {
                let start = start.max(1);
                let end = end.max(start);
                (path.trim(), Some((start, end.min(start + 4_000))))
            } else {
                (trimmed, None)
            }
        } else if let Ok(line) = range.trim().parse::<usize>() {
            let line = line.max(1);
            let start = line.saturating_sub(30).max(1);
            (path.trim(), Some((start, line + 60)))
        } else {
            (trimmed, None)
        }
    } else {
        (trimmed, None)
    };
    if path.is_empty()
        || path.starts_with('/')
        || path.contains('\\')
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        bail!("refused path");
    }
    Ok((path.to_string(), range))
}

fn floor_boundary(text: &str, max: usize) -> usize {
    if max >= text.len() {
        return text.len();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Numbered lines. `range` is 1-based and inclusive. Output stops at `max_chars` bytes.
pub fn format_line_slice(text: &str, range: Option<(usize, usize)>, max_chars: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let total = lines.len();
    if total == 0 {
        return "(empty file)\n".into();
    }
    let (start, end) = match range {
        Some((s, e)) => {
            let end = e.min(total);
            let start = s.min(end).max(1);
            (start, end)
        }
        None => (1, total),
    };
    if start > total {
        return format!("file has {total} lines\n");
    }
    let mut out = String::new();
    for idx in start..=end {
        let Some(line) = lines.get(idx - 1) else {
            break;
        };
        let prefix = format!("{idx:>5}|");
        let marker = format!("…[truncated at line {idx} of {total}]\n");
        let room = max_chars.saturating_sub(out.len());
        if room == 0 {
            break;
        }
        let mut row = format!("{prefix}{line}\n");
        if row.len() > room {
            let tag = " [truncated]";
            let budget = room
                .saturating_sub(marker.len())
                .saturating_sub(prefix.len())
                .saturating_sub(tag.len())
                .saturating_sub(1);
            let cut = floor_boundary(line, budget);
            row = format!("{prefix}{}{tag}\n", crate::text::until(line, cut));
            if out.len() + row.len() + marker.len() > max_chars {
                let keep = max_chars.saturating_sub(out.len());
                let cut_marker = floor_boundary(&marker, keep);
                out.push_str(crate::text::until(&marker, cut_marker));
                break;
            }
            out.push_str(&row);
            out.push_str(&marker);
            break;
        }
        if out.len() + row.len() > max_chars {
            let keep = max_chars.saturating_sub(out.len());
            let cut_marker = floor_boundary(&marker, keep);
            out.push_str(crate::text::until(&marker, cut_marker));
            break;
        }
        out.push_str(&row);
    }
    if end < total && !out.contains("…[truncated") && !out.contains("…[showing") {
        let note = format!("…[showing lines {start}..{end} of {total}]\n");
        if out.len() + note.len() <= max_chars {
            out.push_str(&note);
        }
    }
    out
}

pub async fn run(lookup: &Lookup, searx_url: &str) -> Result<String> {
    match lookup.kind.as_str() {
        "fetch" => fetch_page(&lookup.query).await,
        "agent" => bail!("agent tasks are run by the scheduler, not the browser"),
        _ => search(&lookup.query, searx_url).await,
    }
}

async fn http_get(url: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(4))
        .build()?;
    let resp = client
        .get(url)
        .header(
            "user-agent",
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        )
        .header("accept-language", "en")
        .send()
        .await?;
    if !resp.status().is_success() {
        bail!("status {}", resp.status());
    }
    let bytes = resp.bytes().await?;
    Ok(String::from_utf8_lossy(&bytes).to_string())
}

fn snippets(html: &str) -> String {
    let text = strip_html(html);
    let mut lines: Vec<String> = text
        .lines()
        .map(str::trim)
        .filter(|ln| ln.len() > 40)
        .filter(|ln| {
            let low = ln.to_ascii_lowercase();
            !low.contains("duckduckgo") && !low.contains("javascript")
        })
        .take(12)
        .map(|ln| clip(ln, 280))
        .collect();
    if lines.is_empty() {
        lines.push("The search page had no readable results.".into());
    }
    lines.join("\n")
}

fn strip_html(html: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    let mut skip = 0;
    let lower = html.to_ascii_lowercase();
    let bytes = html.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if skip > 0 {
            skip -= 1;
            i += 1;
            continue;
        }
        if !html.is_char_boundary(i) || !lower.is_char_boundary(i) {
            i += 1;
            continue;
        }
        let rest = crate::text::from(&lower, i);
        if rest.starts_with("<script") || rest.starts_with("<style") {
            let end = if rest.starts_with("<script") {
                "</script>"
            } else {
                "</style>"
            };
            if let Some(pos) = rest.find(end) {
                i += pos + end.len();
                continue;
            }
        }
        let c = crate::text::from(html, i).chars().next().unwrap_or(' ');
        if c == '<' {
            in_tag = true;
        } else if c == '>' {
            in_tag = false;
            out.push(' ');
        } else if !in_tag {
            out.push(c);
        }
        i += c.len_utf8();
    }
    let mut collapsed = String::new();
    let mut space = false;
    for c in out.chars() {
        if c.is_whitespace() {
            if !space {
                collapsed.push('\n');
            }
            space = true;
        } else {
            collapsed.push(c);
            space = false;
        }
    }
    collapsed
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max).collect::<String>())
    }
}

fn urlencoding_min(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_become_lookups_and_leave_the_reply() {
        let (text, tools) = take_requests("See the docs.\n```web\nrust ownership\n```\n");
        assert_eq!(text, "See the docs.");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].kind, "web");
        assert_eq!(tools[0].query, "rust ownership");

        let (text2, tools2) = take_requests(
            "Checking storage.\n```read\nsrc/storage.rs:10-50\n```\n```grep\nappend_public\n```",
        );
        assert_eq!(text2, "Checking storage.");
        assert_eq!(tools2.len(), 2);
        assert_eq!(tools2[0].kind, "read");
        assert_eq!(tools2[1].kind, "grep");
    }

    #[test]
    fn run_script_fence_keeps_interpreter_and_body() {
        let (text, tools) =
            take_requests("Trying a script.\n```run_script interpreter=python3\nprint(1)\n```\n");
        assert_eq!(text, "Trying a script.");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].kind, "run_script");
        assert!(tools[0].query.contains("python3"));
        assert!(tools[0].query.contains("print(1)"));
        let (_, alias) = take_requests("```otsn interpreter=sh\necho hi\n```");
        assert_eq!(alias[0].kind, "run_script");
        let (_, exec) = take_requests("```sh\ntrue\n```");
        assert_eq!(exec[0].kind, "exec");
        let (_, bash) = take_requests("```bash\ntrue\n```");
        assert_eq!(bash[0].kind, "exec");
        let (_, listed) = take_requests("```list_files\nsrc\n```");
        let (_, know) = take_requests("```knowledge_search\nlease window\n```");
        assert_eq!(know[0].kind, "knowledge_search");
        let (_, propose) = take_requests(
            "```propose_knowledge\n{\"rel_path\":\"lease.md\",\"title\":\"Lease\",\"body_markdown\":\"keep it\"}\n```",
        );
        assert_eq!(propose[0].kind, "propose_knowledge");
        assert_eq!(listed[0].kind, "list_files");
        assert_eq!(listed[0].query, "src");
        let (_, diff) = take_requests("```git_diff\n```");
        assert_eq!(diff[0].kind, "git_diff");
        let (_, check) = take_requests("```check\n```");
        assert_eq!(check[0].kind, "check");
    }

    #[test]
    fn read_specs_keep_a_relative_path_and_refuse_escapes() {
        let (path, range) = parse_read_spec("src/storage.rs:10-50").unwrap();
        assert_eq!(path, "src/storage.rs");
        assert_eq!(range, Some((10, 50)));
        let (path, range) = parse_read_spec("./src/main.rs:80").unwrap();
        assert_eq!(path, "src/main.rs");
        assert_eq!(range, Some((50, 140)));
        assert!(parse_read_spec("../etc/passwd").is_err());
        assert!(parse_read_spec("/etc/passwd").is_err());
        assert!(parse_read_spec("src//secret.rs").is_err());
    }

    #[test]
    fn line_slices_use_real_line_numbers_and_stop_at_the_budget() {
        let text = "alpha\nbeta\ngamma\n";
        let slice = format_line_slice(text, Some((2, 3)), 10_000);
        assert!(slice.contains("    2|beta"), "{slice}");
        assert!(slice.contains("    3|gamma"), "{slice}");
        assert!(!slice.contains("alpha"));
        let short = format_line_slice(text, None, 20);
        assert!(short.len() <= 20, "{short}");
        assert!(!short.contains("gamma"), "{short}");
        let long = "x".repeat(200);
        let cut = format_line_slice(&long, None, 40);
        assert!(cut.len() <= 40, "{cut}");
        assert!(cut.contains("truncated"), "{cut}");
        let uni = format!("α{}", "β".repeat(40));
        let sliced = format_line_slice(&uni, None, 30);
        assert!(sliced.is_char_boundary(sliced.len()));
        assert!(sliced.len() <= 30, "{sliced}");
    }

    #[test]
    fn urls_step_over_multibyte_characters() {
        let text = "давай http://example.com/a и ещё";
        assert_eq!(urls_in(text), vec!["http://example.com/a".to_string()]);
        assert!(urls_in("привет, без ссылки").is_empty());
    }

    #[test]
    fn reasoning_can_hide_a_read_fence() {
        let hidden = "I should look.\n```read\nsrc/lib.rs:1-20\n```\nthen answer";
        let lifted = tool_fence_text(hidden);
        assert!(lifted.contains("```read"));
        assert!(lifted.contains("src/lib.rs:1-20"));
        assert!(tool_fence_text("```cpp\nint x;\n```").is_empty());
        let listed = tool_fence_text("next\n```list_files\n.\n```\n");
        assert!(listed.contains("```list_files"));
    }

    #[test]
    fn xml_tool_calls_are_lookups() {
        let reply = "\
<tool_call>
<function=list_files>
<parameter=path>
.
</parameter>
</function>
</tool_call><tool_call>
<function=grep>
<parameter=substring>
import aiosqlite
</parameter>
</function>
</tool_call>";
        let (text, tools) = take_requests(reply);
        assert!(text.is_empty(), "{text}");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].kind, "list_files");
        assert_eq!(tools[0].query, ".");
        assert_eq!(tools[1].kind, "grep");
        assert_eq!(tools[1].query, "import aiosqlite");
        let lifted = xml_tool_text(reply);
        assert!(lifted.contains("<function=list_files>"));
        let (kept, none) = take_requests("<tool_call>not a tool</tool_call>");
        assert!(none.is_empty());
        assert!(kept.contains("not a tool"));
    }

    #[test]
    fn an_agent_fence_is_a_tool_and_rust_is_not() {
        let (text, tools) = take_requests("answer\n```agent\nhuge/qwen\ncheck the parser\n```");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].kind, "agent");
        assert!(!text.contains("check the parser"));
        let (kept, none) = take_requests("```rust\nfn main() {}\n```");
        assert!(none.is_empty());
        assert!(kept.contains("fn main"));
    }

    #[test]
    fn a_code_fence_stays_in_the_reply() {
        let (text, tools) = take_requests("```rust\nfn main() {}\n```");
        assert!(tools.is_empty());
        assert!(text.contains("fn main"));
    }

    #[test]
    fn a_patch_request_without_a_diff_opens_the_named_file() {
        let lookup = forced_lookup(
            "patch src/parser.rs to accept empty input",
            "I would change the parser.",
        )
        .unwrap();
        assert_eq!(lookup.kind, "read");
        assert_eq!(lookup.query, "src/parser.rs");
        assert!(forced_lookup("hello there", "fine").is_none());
        assert!(forced_lookup("fix the parser", "```diff\n+ok\n```").is_none());
        let grep = forced_lookup("where is verify_task_sig used", "I am not sure").unwrap();
        assert_eq!(grep.kind, "grep");
        assert_eq!(grep.query, "verify");
    }

    #[test]
    fn a_read_fence_may_name_the_file_on_the_info_line() {
        let (_, tools) = take_requests("```read with build.sh\n```");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].kind, "read");
        assert_eq!(tools[0].query, "build.sh");
        let (_, one_line) = take_requests("I'll try.\n```read backend/game_logic.py```\n");
        assert_eq!(one_line.len(), 1);
        assert_eq!(one_line[0].query, "backend/game_logic.py");
        let (_, rag) = take_requests("```rag\nwhere is the parser\n```");
        assert_eq!(rag.len(), 1);
        assert_eq!(rag[0].kind, "rag");
        assert_eq!(rag[0].query, "where is the parser");
        let (_, bracket) = take_requests("[read:\n  path: backend/game_logic.py\n]\n");
        assert_eq!(bracket.len(), 1);
        assert_eq!(bracket[0].kind, "read");
        assert_eq!(bracket[0].query, "backend/game_logic.py");
        assert!(answer_is_stub("```read or ```grep fences and stop."));
        assert!(!answer_is_stub("change build.sh\n```diff\n+ok\n```"));
        assert!(answer_continues_lookup("Продолжу чтение остальных файлов."));
        assert!(answer_continues_lookup(
            "I'll continue reading the remaining files."
        ));
        assert!(!answer_continues_lookup(
            "CONSENSUS: the patch matches the contract."
        ));
        assert!(!answer_continues_lookup(
            "Продолжу чтение.\n```read src/browse.rs\n```"
        ));
        assert!(answer_unfinished_lookup("", true));
        assert!(answer_unfinished_lookup(
            "Продолжу чтение остальных файлов.",
            false
        ));
        assert!(answer_unfinished_lookup("```grep hermes\n```", false));
        assert!(!answer_unfinished_lookup(
            "CONSENSUS: the patch matches the contract.",
            false
        ));
    }
}
