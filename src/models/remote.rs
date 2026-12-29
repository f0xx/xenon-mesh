use super::{map_role, ChatTurn, ConcreteKind, StreamEvent};
use crate::config::Sampling;
use crate::tools::ToolAccum;
use anyhow::{bail, Result};
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;
use tracing::{info, warn};

pub fn openai_root(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/v1") {
        b.to_string()
    } else {
        format!("{b}/v1")
    }
}

pub fn ollama_base(base: &str) -> bool {
    let b = base.trim().to_ascii_lowercase();
    b.contains(":11434") || b.contains("//ollama")
}

pub fn service_root(base: &str) -> String {
    let b = base.trim().trim_end_matches('/');
    b.strip_suffix("/v1").unwrap_or(b).to_string()
}

pub fn api_error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v["error"]["message"]
                .as_str()
                .or_else(|| v["error"].as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| body.chars().take(240).collect())
}

pub fn feed_sse(buf: &mut String, chunk: &str, mut on_data: impl FnMut(&str)) {
    buf.push_str(chunk);
    while let Some(pos) = buf.find('\n') {
        let line = crate::text::until(buf, pos).trim().to_string();
        buf.drain(..=pos);
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if !data.is_empty() {
                on_data(data);
            }
        }
    }
}

pub fn openai_delta_parts(v: &Value) -> (String, String) {
    let choice = &v["choices"][0];
    let delta = &choice["delta"];
    let mut content = delta["content"].as_str().unwrap_or("").to_string();
    if content.is_empty() {
        content = choice["message"]["content"]
            .as_str()
            .or_else(|| choice["text"].as_str())
            .unwrap_or("")
            .to_string();
    }
    let mut reasoning = reasoning_text(delta);
    if reasoning.is_empty() {
        reasoning = reasoning_text(&choice["message"]);
    }
    (content, reasoning)
}

fn field_text(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.to_string();
    }
    let Some(items) = value.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for item in items {
        if let Some(text) = item.as_str() {
            out.push_str(text);
        } else if let Some(text) = item.get("text").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
    out
}

fn reasoning_text(value: &Value) -> String {
    for key in ["reasoning", "reasoning_content", "thinking"] {
        let text = field_text(&value[key]);
        if !text.is_empty() {
            return text;
        }
    }
    field_text(&value["reasoning_details"])
}

fn safe_emit_len(s: &str, keep: usize) -> usize {
    let mut emit = s.len().saturating_sub(keep);
    while emit > 0 && !s.is_char_boundary(emit) {
        emit -= 1;
    }
    emit
}

fn take_prefix(text: &mut String, end: usize) -> String {
    let piece = crate::text::until(text, end).to_string();
    crate::text::drain_until(text, end);
    piece
}

const THINK_OPEN: &[&str] = &["<think>", "<thinking>", "<reasoning>"];
const THINK_CLOSE: &[&str] = &["</think>", "</thinking>", "</reasoning>"];

/// Splits streamed content into visible text and think-tag interiors.
/// A tag may arrive across chunk boundaries.
#[derive(Default)]
pub struct ThinkSplit {
    hold: String,
    in_think: bool,
}

impl ThinkSplit {
    pub fn push(&mut self, chunk: &str) -> (String, String) {
        self.hold.push_str(chunk);
        self.drain(false)
    }

    pub fn finish(&mut self) -> (String, String) {
        self.drain(true)
    }

    fn drain(&mut self, finish: bool) -> (String, String) {
        let mut visible = String::new();
        let mut thought = String::new();
        loop {
            if self.in_think {
                if let Some((at, len)) = find_think_tag(&self.hold, THINK_CLOSE) {
                    thought.push_str(&take_prefix(&mut self.hold, at));
                    let _ = take_prefix(&mut self.hold, len);
                    self.in_think = false;
                    continue;
                }
                if finish {
                    thought.push_str(&self.hold);
                    self.hold.clear();
                    break;
                }
                let keep = think_partial(&self.hold, THINK_CLOSE);
                let emit = safe_emit_len(&self.hold, keep);
                thought.push_str(&take_prefix(&mut self.hold, emit));
                break;
            }
            if let Some((at, len)) = find_think_tag(&self.hold, THINK_OPEN) {
                visible.push_str(&take_prefix(&mut self.hold, at));
                let _ = take_prefix(&mut self.hold, len);
                self.in_think = true;
                continue;
            }
            if let Some((at, len)) = find_think_tag(&self.hold, THINK_CLOSE) {
                visible.push_str(&take_prefix(&mut self.hold, at));
                let _ = take_prefix(&mut self.hold, len);
                continue;
            }
            if finish {
                visible.push_str(&self.hold);
                self.hold.clear();
                break;
            }
            let keep =
                think_partial(&self.hold, THINK_OPEN).max(think_partial(&self.hold, THINK_CLOSE));
            let emit = safe_emit_len(&self.hold, keep);
            visible.push_str(&take_prefix(&mut self.hold, emit));
            break;
        }
        (visible, thought)
    }
}

fn find_think_tag(text: &str, tags: &[&str]) -> Option<(usize, usize)> {
    let lower = text.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for tag in tags {
        if let Some(at) = lower.find(tag) {
            if best.is_none_or(|(prev, _)| at < prev) {
                best = Some((at, tag.len()));
            }
        }
    }
    best
}

fn think_partial(text: &str, tags: &[&str]) -> usize {
    let lower = text.to_ascii_lowercase();
    let mut keep = 0;
    for tag in tags {
        let max = tag.len().saturating_sub(1).min(lower.len());
        for n in 1..=max {
            let start = lower.len() - n;
            if !lower.is_char_boundary(start) {
                continue;
            }
            if tag.starts_with(crate::text::from(&lower, start)) {
                keep = keep.max(n);
            }
        }
    }
    keep
}

async fn emit_split(
    split: &mut ThinkSplit,
    chunk: &str,
    full: &mut String,
    thoughts: &mut String,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    finish: bool,
) {
    let (visible, thought) = if finish {
        split.finish()
    } else {
        split.push(chunk)
    };
    if !thought.is_empty() {
        thoughts.push_str(&thought);
        emit(
            tx,
            StreamEvent::Thought {
                text: thought,
                model: String::new(),
            },
        )
        .await;
    }
    if !visible.is_empty() {
        full.push_str(&visible);
        emit(
            tx,
            StreamEvent::Delta {
                text: visible,
                model: String::new(),
            },
        )
        .await;
    }
}

pub fn explain_error(err: &reqwest::Error) -> String {
    let mut out = err.to_string();
    let mut src = std::error::Error::source(err);
    while let Some(next) = src {
        let text = next.to_string();
        if !text.is_empty() && !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        src = next.source();
    }
    out
}

async fn next_chunk(resp: &mut reqwest::Response, idle: Duration) -> Result<Option<Vec<u8>>> {
    match tokio::time::timeout(idle, resp.chunk()).await {
        Ok(Ok(Some(chunk))) => Ok(Some(chunk.to_vec())),
        Ok(Ok(None)) => Ok(None),
        Ok(Err(err)) => bail!("{}", explain_error(&err)),
        Err(_) => bail!(
            "timed out after {}s with no further response from the model",
            idle.as_secs()
        ),
    }
}

pub fn openai_completion_text(v: &Value) -> Option<String> {
    v["choices"][0]["message"]["content"]
        .as_str()
        .map(|s| s.to_string())
        .filter(|s| !s.is_empty())
}

pub fn openai_embedding(v: &Value) -> Option<Vec<f32>> {
    let arr = v["data"][0]["embedding"].as_array()?;
    Some(
        arr.iter()
            .filter_map(|x| x.as_f64().map(|f| f as f32))
            .collect(),
    )
}

pub fn ollama_embedding(v: &Value) -> Option<Vec<f32>> {
    let arr = v["embeddings"]
        .get(0)
        .and_then(|e| e.as_array())
        .or_else(|| v["embedding"].as_array())?;
    Some(
        arr.iter()
            .filter_map(|x| x.as_f64().map(|f| f as f32))
            .collect(),
    )
}

pub fn openai_model_ids(v: &Value) -> Vec<String> {
    openai_model_windows(v)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

pub fn openai_model_windows(v: &Value) -> Vec<(String, Option<u32>)> {
    v["data"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| {
                    let id = m["id"].as_str()?.to_string();
                    Some((id, crate::tools::discovered_from_model(m)))
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn ollama_model_ids(v: &Value) -> Vec<String> {
    v["models"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m["name"].as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

pub fn ollama_parts(v: &Value) -> (String, String, bool) {
    let content = v["message"]["content"].as_str().unwrap_or("").to_string();
    let mut thinking = v["message"]["thinking"].as_str().unwrap_or("").to_string();
    if thinking.is_empty() {
        thinking = reasoning_text(&v["message"]);
    }
    let done = v["done"].as_bool().unwrap_or(false);
    (content, thinking, done)
}

pub fn ollama_done_reason(v: &Value) -> String {
    v.get("done_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

pub fn kind_from_openapi(v: &Value) -> Option<ConcreteKind> {
    let paths = v.get("paths")?.as_object()?;
    let mut openai = false;
    let mut ollama = false;
    for p in paths.keys() {
        if p.contains("chat/completions") {
            openai = true;
        }
        if p.contains("/api/chat") {
            ollama = true;
        }
    }
    if openai {
        Some(ConcreteKind::OpenAi)
    } else if ollama {
        Some(ConcreteKind::Ollama)
    } else {
        None
    }
}

fn messages(system_ctx: &str, turns: &[ChatTurn], kind: ConcreteKind) -> Vec<Value> {
    let mut out = Vec::new();
    if !system_ctx.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_ctx}));
    }
    for t in turns {
        if t.role == "system" {
            out.push(json!({"role": "system", "content": t.text}));
            continue;
        }
        if t.role == "tool" {
            out.push(json!({
                "role": "tool",
                "tool_call_id": t.tool_call_id,
                "content": t.text
            }));
            continue;
        }
        if !t.tool_calls.is_empty() {
            let calls: Vec<Value> = t
                .tool_calls
                .iter()
                .map(|call| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {"name": call.name, "arguments": call.arguments}
                    })
                })
                .collect();
            out.push(json!({
                "role": "assistant",
                "content": t.text,
                "tool_calls": calls
            }));
            continue;
        }
        let role = map_role(kind, &t.role);
        let images: Vec<_> = t
            .attachments
            .iter()
            .filter(|a| a.mime_type.starts_with("image/"))
            .collect();
        let mut text = t.text.clone();
        for att in t
            .attachments
            .iter()
            .filter(|a| !a.mime_type.starts_with("image/"))
        {
            match base64_decode(&att.data_base64)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
            {
                Some(s) => text.push_str(&format!("\n\n[file: {}]\n{s}", att.name)),
                None => text.push_str(&format!("\n\n[file: {} attached]", att.name)),
            }
        }
        if images.is_empty() {
            out.push(json!({"role": role, "content": text}));
        } else {
            let mut parts = vec![json!({"type": "text", "text": text})];
            for img in images {
                parts.push(json!({
                    "type": "image_url",
                    "image_url": { "url": format!("data:{};base64,{}", img.mime_type, img.data_base64) }
                }));
            }
            out.push(json!({"role": role, "content": parts}));
        }
    }
    out
}

fn b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn base64_decode(data: &str) -> Result<Vec<u8>, ()> {
    let bytes: Vec<u8> = data.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes.len() - i < 2 {
            return Err(());
        }
        let a = b64_val(bytes[i]).ok_or(())?;
        let b = b64_val(bytes[i + 1]).ok_or(())?;
        let c_pad = bytes.get(i + 2).copied().unwrap_or(b'=') == b'=';
        let d_pad = bytes.get(i + 3).copied().unwrap_or(b'=') == b'=';
        let c = if c_pad {
            0
        } else {
            b64_val(bytes[i + 2]).ok_or(())?
        };
        let d = if d_pad {
            0
        } else {
            b64_val(*bytes.get(i + 3).ok_or(())?).ok_or(())?
        };
        out.push((a << 2) | (b >> 4));
        if !c_pad {
            out.push((b << 4) | (c >> 2));
        }
        if !d_pad {
            out.push((c << 6) | d);
        }
        i += 4;
    }
    Ok(out)
}

fn auth(req: reqwest::RequestBuilder, api_key: &str) -> reqwest::RequestBuilder {
    if api_key.is_empty() {
        req
    } else {
        req.bearer_auth(api_key)
    }
}

async fn error_from(resp: reqwest::Response) -> anyhow::Error {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    anyhow::anyhow!("status={} {}", status.as_u16(), api_error_message(&body))
}

pub async fn get_json(http: &Client, url: &str) -> Result<Value> {
    let resp = http.get(url).send().await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    Ok(resp.json().await?)
}

pub async fn openai_list_models(http: &Client, base: &str, api_key: &str) -> Result<Vec<String>> {
    let resp = auth(http.get(format!("{}/models", openai_root(base))), api_key)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    Ok(openai_model_ids(&resp.json().await?))
}

pub async fn openai_list_windows(
    http: &Client,
    base: &str,
    api_key: &str,
) -> Result<Vec<(String, Option<u32>)>> {
    let resp = auth(http.get(format!("{}/models", openai_root(base))), api_key)
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    Ok(openai_model_windows(&resp.json().await?))
}

pub async fn ollama_list_models(http: &Client, base: &str) -> Result<Vec<String>> {
    let resp = http
        .get(format!("{}/api/tags", service_root(base)))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    Ok(ollama_model_ids(&resp.json().await?))
}

pub async fn openai_embed(
    http: &Client,
    base: &str,
    api_key: &str,
    model: &str,
    text: &str,
    timeout: Duration,
) -> Result<Vec<f32>> {
    let resp = auth(
        http.post(format!("{}/embeddings", openai_root(base)))
            .timeout(timeout),
        api_key,
    )
    .json(&json!({"model": model, "input": text}))
    .send()
    .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    openai_embedding(&resp.json().await?).ok_or_else(|| anyhow::anyhow!("missing embedding"))
}

pub async fn ollama_embed(
    http: &Client,
    base: &str,
    model: &str,
    text: &str,
    timeout: Duration,
) -> Result<Vec<f32>> {
    let resp = http
        .post(format!("{}/api/embed", service_root(base)))
        .timeout(timeout)
        .json(&json!({"model": model, "input": text}))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    ollama_embedding(&resp.json().await?).ok_or_else(|| anyhow::anyhow!("missing embedding"))
}

fn openai_payload(
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    sampling: Sampling,
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "temperature": sampling.temperature.unwrap_or(0.2),
        "messages": messages(system_ctx, turns, ConcreteKind::OpenAi)
    });
    if stream {
        body["stream"] = json!(true);
        body["stream_options"] = json!({ "include_usage": true });
    }
    if let Some(top_p) = sampling.top_p {
        body["top_p"] = json!(top_p);
    }
    if let Some(max_tokens) = sampling.max_tokens {
        body["max_tokens"] = json!(max_tokens);
    }
    if let Some(penalty) = sampling.frequency_penalty {
        body["frequency_penalty"] = json!(penalty);
    }
    if let Some(penalty) = sampling.presence_penalty {
        body["presence_penalty"] = json!(penalty);
    }
    if let Some(effort) = sampling.reasoning_effort {
        body["reasoning_effort"] = json!(effort.as_str());
    }
    if sampling.offer_tools {
        body["tools"] = sampling
            .session_tools
            .clone()
            .unwrap_or_else(crate::tools::openai_tools);
        body["tool_choice"] = json!("auto");
    }
    body
}

fn with_hermes_options(mut body: Value, base: &str, sampling: Sampling) -> Value {
    if crate::hermes::is_loopback_hermes(base) {
        if let Some(effort) = sampling.reasoning_effort {
            body["model_options"] = json!({ "reasoning_effort": effort.as_str() });
        }
    }
    body
}

fn ollama_payload(
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    sampling: Sampling,
    stream: bool,
) -> Value {
    let mut body = json!({
        "model": model,
        "stream": stream,
        "messages": messages(system_ctx, turns, ConcreteKind::Ollama)
    });
    let think = sampling.think.or_else(|| {
        sampling
            .reasoning_effort
            .map(|effort| effort != crate::config::ReasoningEffort::None)
    });
    if let Some(think) = think {
        body["think"] = json!(think);
    }
    let mut options = serde_json::Map::new();
    if let Some(num_ctx) = sampling.num_ctx {
        options.insert("num_ctx".into(), json!(num_ctx));
    }
    if let Some(temperature) = sampling.temperature {
        options.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = sampling.top_p {
        options.insert("top_p".into(), json!(top_p));
    }
    if let Some(repeat_penalty) = sampling.repeat_penalty {
        options.insert("repeat_penalty".into(), json!(repeat_penalty));
    }
    if let Some(window) = sampling.repeat_last_n {
        options.insert("repeat_last_n".into(), json!(window));
    }
    if let Some(penalty) = sampling.frequency_penalty {
        options.insert("frequency_penalty".into(), json!(penalty));
    }
    if let Some(penalty) = sampling.presence_penalty {
        options.insert("presence_penalty".into(), json!(penalty));
    }
    if let Some(max_tokens) = sampling.max_tokens {
        options.insert("num_predict".into(), json!(max_tokens));
    }
    if !options.is_empty() {
        body["options"] = Value::Object(options);
    }
    body
}

pub async fn openai_generate(
    http: &Client,
    base: &str,
    api_key: &str,
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    timeout: Duration,
    sampling: Sampling,
) -> Result<String> {
    let resp = auth(
        http.post(format!("{}/chat/completions", openai_root(base)))
            .timeout(timeout),
        api_key,
    )
    .json(&with_hermes_options(
        openai_payload(model, system_ctx, turns, sampling.clone(), false),
        base,
        sampling,
    ))
    .send()
    .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    let v: Value = resp.json().await?;
    openai_completion_text(&v).ok_or_else(|| anyhow::anyhow!("empty completion"))
}

pub async fn ollama_generate(
    http: &Client,
    base: &str,
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    timeout: Duration,
    sampling: Sampling,
) -> Result<String> {
    let resp = http
        .post(format!("{}/api/chat", service_root(base)))
        .timeout(timeout)
        .json(&ollama_payload(model, system_ctx, turns, sampling, false))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    let v: Value = resp.json().await?;
    v["message"]["content"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .ok_or_else(|| anyhow::anyhow!("empty completion"))
}

pub async fn openai_stream(
    http: &Client,
    base: &str,
    api_key: &str,
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    timeout: Duration,
    sampling: Sampling,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
) -> Result<String> {
    let resp = auth(
        http.post(format!("{}/chat/completions", openai_root(base))),
        api_key,
    )
    .json(&with_hermes_options(
        openai_payload(model, system_ctx, turns, sampling.clone(), true),
        base,
        sampling.clone(),
    ))
    .send()
    .await?;
    if !resp.status().is_success() {
        let err = error_from(resp).await;
        warn!(model, error = %err, "openai completion rejected");
        return Err(err);
    }
    read_openai_sse(
        resp,
        timeout,
        tx,
        sampling.lift_thought_fences.unwrap_or(true),
        model,
    )
    .await
}

pub async fn ollama_stream(
    http: &Client,
    base: &str,
    model: &str,
    system_ctx: &str,
    turns: &[ChatTurn],
    timeout: Duration,
    sampling: Sampling,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
) -> Result<String> {
    let lift = sampling.lift_thought_fences.unwrap_or(true);
    let resp = http
        .post(format!("{}/api/chat", service_root(base)))
        .json(&ollama_payload(model, system_ctx, turns, sampling, true))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(error_from(resp).await);
    }
    let mut full = String::new();
    let mut thoughts = String::new();
    let mut buf = String::new();
    let mut hold = crate::utf8::Utf8Hold::default();
    let mut split = ThinkSplit::default();
    let mut calls = crate::tools::ToolAccum::default();
    let mut done_reason = String::new();
    let mut resp = resp;
    loop {
        let chunk = match next_chunk(&mut resp, timeout).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                warn!(error = %err, empty = full.is_empty(), "ollama stream read failed");
                if full.is_empty() {
                    return Err(err);
                }
                let note = format!("\n[ERROR] {err:#}");
                full.push_str(&note);
                emit(
                    tx,
                    StreamEvent::Delta {
                        text: note,
                        model: String::new(),
                    },
                )
                .await;
                break;
            }
        };
        buf.push_str(&hold.push(&chunk));
        while let Some(pos) = buf.find('\n') {
            let line = crate::text::until(&buf, pos).trim().to_string();
            buf.drain(..=pos);
            if line.is_empty() {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<Value>(&line) {
                apply_ollama_line(
                    &v,
                    &mut split,
                    &mut full,
                    &mut thoughts,
                    &mut calls,
                    &mut done_reason,
                    tx,
                )
                .await;
            }
        }
    }
    buf.push_str(&hold.finish());
    if !buf.trim().is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(buf.trim()) {
            apply_ollama_line(
                &v,
                &mut split,
                &mut full,
                &mut thoughts,
                &mut calls,
                &mut done_reason,
                tx,
            )
            .await;
        }
    }
    emit_split(&mut split, "", &mut full, &mut thoughts, tx, true).await;
    let finished = calls.finish();
    let had_calls = !finished.is_empty();
    if had_calls {
        emit(
            tx,
            StreamEvent::Calls {
                calls: finished.clone(),
                model: String::new(),
            },
        )
        .await;
        if full.trim().is_empty() {
            let fences = crate::tools::calls_as_fences(&finished);
            if !fences.trim().is_empty() {
                full.push_str(&fences);
                emit(
                    tx,
                    StreamEvent::Delta {
                        text: fences,
                        model: String::new(),
                    },
                )
                .await;
            }
        }
    } else if lift {
        if let Some(extra) = missed_tool_fences(&full, &thoughts) {
            full.push('\n');
            full.push_str(&extra);
            emit(
                tx,
                StreamEvent::Delta {
                    text: format!("\n{extra}"),
                    model: String::new(),
                },
            )
            .await;
        }
    }
    if full.trim().is_empty() && !had_calls {
        warn!(
            model,
            done_reason = %done_reason,
            thought_chars = thoughts.chars().count(),
            "ollama stream produced no visible text and no tool calls"
        );
    } else {
        info!(
            model,
            done_reason = %done_reason,
            text_chars = full.chars().count(),
            thought_chars = thoughts.chars().count(),
            calls = had_calls,
            "ollama stream finished"
        );
    }
    Ok(full)
}

async fn apply_ollama_line(
    v: &Value,
    split: &mut ThinkSplit,
    full: &mut String,
    thoughts: &mut String,
    calls: &mut crate::tools::ToolAccum,
    done_reason: &mut String,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
) {
    calls.push_delta(v);
    let reason = ollama_done_reason(v);
    if !reason.is_empty() {
        *done_reason = reason;
    }
    let (content, thinking, _done) = ollama_parts(v);
    if !thinking.is_empty() {
        thoughts.push_str(&thinking);
        emit(
            tx,
            StreamEvent::Thought {
                text: thinking,
                model: String::new(),
            },
        )
        .await;
    }
    if !content.is_empty() {
        emit_split(split, &content, full, thoughts, tx, false).await;
    }
    if let Some(usage) = crate::pulse::usage_from_ollama(v) {
        emit(tx, meter_event(&usage)).await;
    }
}

async fn emit(tx: &tokio::sync::mpsc::Sender<StreamEvent>, ev: StreamEvent) {
    let _ = tx.send(ev).await;
}

fn meter_event(usage: &crate::pulse::Usage) -> StreamEvent {
    StreamEvent::Meter {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        thought_tokens: usage.thought_tokens,
        cached_tokens: usage.cached_tokens,
        prompt_eval_ns: usage.prompt_eval_ns,
        eval_ns: usage.eval_ns,
        model: String::new(),
    }
}

fn apply_openai_data(
    data: &str,
    full: &mut String,
    thoughts: &mut String,
    pending: &mut Vec<StreamEvent>,
    split: &mut ThinkSplit,
    calls: &mut crate::tools::ToolAccum,
    finish: &mut String,
) {
    if let Ok(v) = serde_json::from_str::<Value>(data) {
        calls.push_delta(&v);
        if let Some(reason) = crate::tools::finish_reason(&v) {
            *finish = reason;
        }
        let tool_text = crate::tools::tool_delta_text(&v);
        if !tool_text.is_empty() {
            pending.push(StreamEvent::Tool {
                text: tool_text,
                model: String::new(),
            });
        }
    }
    if data == "[DONE]" {
        return;
    }
    match serde_json::from_str::<Value>(data) {
        Ok(v) => {
            let (content, reasoning) = openai_delta_parts(&v);
            if !reasoning.is_empty() {
                thoughts.push_str(&reasoning);
                pending.push(StreamEvent::Thought {
                    text: reasoning,
                    model: String::new(),
                });
            }
            if !content.is_empty() {
                let (visible, thought) = split.push(&content);
                if !thought.is_empty() {
                    thoughts.push_str(&thought);
                    pending.push(StreamEvent::Thought {
                        text: thought,
                        model: String::new(),
                    });
                }
                if !visible.is_empty() {
                    full.push_str(&visible);
                    pending.push(StreamEvent::Delta {
                        text: visible,
                        model: String::new(),
                    });
                }
            }
            if let Some(usage) = crate::pulse::usage_from_openai(&v) {
                pending.push(meter_event(&usage));
            }
        }
        Err(err) => {
            warn!(
                bytes = data.len(),
                error = %err,
                "openai stream json parse failed"
            );
        }
    }
}

fn flush_think_split(
    split: &mut ThinkSplit,
    full: &mut String,
    thoughts: &mut String,
    pending: &mut Vec<StreamEvent>,
) {
    let (visible, thought) = split.finish();
    if !thought.is_empty() {
        thoughts.push_str(&thought);
        pending.push(StreamEvent::Thought {
            text: thought,
            model: String::new(),
        });
    }
    if !visible.is_empty() {
        full.push_str(&visible);
        pending.push(StreamEvent::Delta {
            text: visible,
            model: String::new(),
        });
    }
}

async fn read_openai_sse(
    mut resp: reqwest::Response,
    idle: Duration,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    lift: bool,
    model: &str,
) -> Result<String> {
    let mut full = String::new();
    let mut thoughts = String::new();
    let mut buf = String::new();
    let mut hold = crate::utf8::Utf8Hold::default();
    let mut split = ThinkSplit::default();
    let mut calls = ToolAccum::default();
    let mut finish = String::new();
    loop {
        let chunk = match next_chunk(&mut resp, idle).await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(err) => {
                warn!(model, error = %err, empty = full.is_empty(), "openai stream read failed");
                if full.is_empty() {
                    return Err(err);
                }
                let note = format!("\n[ERROR] {err:#}");
                full.push_str(&note);
                let _ = tx
                    .send(StreamEvent::Delta {
                        text: note,
                        model: String::new(),
                    })
                    .await;
                break;
            }
        };
        let mut pending = Vec::new();
        feed_sse(&mut buf, &hold.push(&chunk), |data| {
            apply_openai_data(
                data,
                &mut full,
                &mut thoughts,
                &mut pending,
                &mut split,
                &mut calls,
                &mut finish,
            );
        });
        // Some servers send one JSON object, or NDJSON, instead of SSE.
        while let Some(pos) = buf.find('\n') {
            let line = crate::text::until(&buf, pos).trim().to_string();
            buf.drain(..=pos);
            if line.starts_with('{') {
                apply_openai_data(
                    &line,
                    &mut full,
                    &mut thoughts,
                    &mut pending,
                    &mut split,
                    &mut calls,
                    &mut finish,
                );
            }
        }
        for ev in pending {
            emit(tx, ev).await;
        }
    }
    buf.push_str(&hold.finish());
    let tail = buf.trim();
    if let Some(rest) = tail.strip_prefix("data:") {
        let mut pending = Vec::new();
        apply_openai_data(
            rest.trim(),
            &mut full,
            &mut thoughts,
            &mut pending,
            &mut split,
            &mut calls,
            &mut finish,
        );
        flush_think_split(&mut split, &mut full, &mut thoughts, &mut pending);
        for ev in pending {
            emit(tx, ev).await;
        }
    } else if full.is_empty() && tail.starts_with('{') {
        let mut pending = Vec::new();
        apply_openai_data(
            tail,
            &mut full,
            &mut thoughts,
            &mut pending,
            &mut split,
            &mut calls,
            &mut finish,
        );
        flush_think_split(&mut split, &mut full, &mut thoughts, &mut pending);
        for ev in pending {
            emit(tx, ev).await;
        }
    } else {
        let mut pending = Vec::new();
        flush_think_split(&mut split, &mut full, &mut thoughts, &mut pending);
        for ev in pending {
            emit(tx, ev).await;
        }
    }
    let finished = calls.finish();
    let had_calls = !finished.is_empty();
    for call in &finished {
        if !crate::tools::call_ready(call) {
            warn!(
                model,
                tool = %call.name,
                call_id = %call.id,
                arg_chars = call.arguments.chars().count(),
                finish = %finish,
                "openai tool call arguments incomplete or invalid"
            );
        }
    }
    if had_calls {
        info!(
            model,
            calls = finished.len(),
            finish = %finish,
            text_chars = full.chars().count(),
            thought_chars = thoughts.chars().count(),
            "openai stream finished with tool calls"
        );
        emit(
            tx,
            StreamEvent::Calls {
                calls: finished,
                model: String::new(),
            },
        )
        .await;
    } else if lift {
        if let Some(extra) = missed_tool_fences(&full, &thoughts) {
            full.push('\n');
            full.push_str(&extra);
            emit(
                tx,
                StreamEvent::Delta {
                    text: format!("\n{extra}"),
                    model: String::new(),
                },
            )
            .await;
        }
    }
    if full.trim().is_empty() && !had_calls && finish == "length" {
        warn!(model, finish = %finish, thought_chars = thoughts.chars().count(), "openai generation hit the length cap");
        bail!("generation hit the length cap");
    }
    if full.trim().is_empty() && !had_calls {
        warn!(
            model,
            finish = %finish,
            thought_chars = thoughts.chars().count(),
            "openai stream produced no visible text and no tool calls"
        );
    } else {
        info!(
            model,
            finish = %finish,
            text_chars = full.chars().count(),
            thought_chars = thoughts.chars().count(),
            calls = had_calls,
            "openai stream finished"
        );
    }
    Ok(full)
}

fn missed_tool_fences(answer: &str, thoughts: &str) -> Option<String> {
    if thoughts.is_empty() {
        return None;
    }
    let (_, asked) = crate::browse::take_requests(answer);
    if !asked.is_empty() {
        return None;
    }
    let mut extra = crate::browse::tool_fence_text(thoughts);
    let xml = crate::browse::xml_tool_text(thoughts);
    if !xml.trim().is_empty() {
        if !extra.ends_with('\n') && !extra.is_empty() {
            extra.push('\n');
        }
        extra.push_str(&xml);
    }
    if extra.trim().is_empty() {
        None
    } else {
        Some(extra)
    }
}

pub async fn detect_kind(http: &Client, base: &str, openapi_url: &str) -> Result<ConcreteKind> {
    if !openapi_url.trim().is_empty() {
        if let Ok(v) = get_json(http, openapi_url.trim()).await {
            if let Some(k) = kind_from_openapi(&v) {
                return Ok(k);
            }
        }
    }
    let root = service_root(base);
    for path in ["/openapi.json", "/swagger.json", "/v1/openapi.json"] {
        if let Ok(v) = get_json(http, &format!("{root}{path}")).await {
            if let Some(k) = kind_from_openapi(&v) {
                return Ok(k);
            }
        }
    }
    if openai_list_models(http, base, "").await.is_ok() {
        return Ok(ConcreteKind::OpenAi);
    }
    if ollama_list_models(http, base).await.is_ok() {
        return Ok(ConcreteKind::Ollama);
    }
    bail!("no OpenAI-compatible or Ollama chat API at {base}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn roots_and_openapi_detection() {
        assert_eq!(
            openai_root("http://models.internal:11434"),
            "http://models.internal:11434/v1"
        );
        assert_eq!(
            openai_root("http://models.internal:11434/v1/"),
            "http://models.internal:11434/v1"
        );
        assert_eq!(
            service_root("http://models.internal:11434/v1"),
            "http://models.internal:11434"
        );
        let spec = json!({"paths": {"/v1/chat/completions": {}, "/v1/embeddings": {}}});
        assert_eq!(kind_from_openapi(&spec), Some(ConcreteKind::OpenAi));
        let ollama = json!({"paths": {"/api/chat": {}, "/api/tags": {}}});
        assert_eq!(kind_from_openapi(&ollama), Some(ConcreteKind::Ollama));
        assert_eq!(kind_from_openapi(&json!({"paths": {"/health": {}}})), None);
    }

    #[test]
    fn parses_openai_stream_chunks_including_reasoning() {
        let v = json!({"choices":[{"delta":{"content":"pong","reasoning":"short"}}]});
        assert_eq!(openai_delta_parts(&v), ("pong".into(), "short".into()));
        let thinking = json!({"choices":[{"delta":{"thinking":"plan","content":"go"}}]});
        assert_eq!(openai_delta_parts(&thinking), ("go".into(), "plan".into()));
        let details = json!({"choices":[{"delta":{"reasoning_details":[{"text":"step"}]}}]});
        assert_eq!(openai_delta_parts(&details).1, "step");
        let done = json!({"choices":[{"message":{"content":"pong"}}]});
        assert_eq!(openai_completion_text(&done).as_deref(), Some("pong"));
        let emb = json!({"data":[{"embedding":[0.5, 1.5]}]});
        assert_eq!(openai_embedding(&emb), Some(vec![0.5, 1.5]));
        let mut buf = String::new();
        let mut got = Vec::new();
        feed_sse(&mut buf, "data: {\"a\":1}\n\ndata: [DONE]\n", |d| {
            got.push(d.to_string())
        });
        assert_eq!(got, vec!["{\"a\":1}".to_string(), "[DONE]".to_string()]);
        assert_eq!(base64_decode("aGk=").unwrap(), b"hi");
    }

    #[test]
    fn parses_ollama_tags_and_chat_line() {
        let tags = json!({"models":[{"name":"coder:7b"},{"name":"general:7b"}]});
        assert_eq!(
            ollama_model_ids(&tags),
            vec!["coder:7b".to_string(), "general:7b".to_string()]
        );
        let line = json!({"message":{"content":"hi","thinking":"hmm"},"done":false});
        assert_eq!(ollama_parts(&line), ("hi".into(), "hmm".into(), false));
        let reasoned =
            json!({"message":{"content":"","reasoning":"plan"},"done":true,"done_reason":"stop"});
        assert_eq!(ollama_parts(&reasoned), ("".into(), "plan".into(), true));
        assert_eq!(ollama_done_reason(&reasoned), "stop");
        let mut sampling = Sampling::default();
        sampling.think = Some(false);
        sampling.temperature = Some(0.2);
        let body = ollama_payload("qwen", "", &[], sampling.clone(), false);
        assert_eq!(body["think"], json!(false));
        let temp = body["options"]["temperature"].as_f64().unwrap();
        assert!((temp - 0.2).abs() < 0.001, "{temp}");
        assert!(ollama_base("http://zenbook-ux582l:11434/v1"));
        assert!(!ollama_base("https://api.openai.com/v1"));
        let mut split = ThinkSplit::default();
        let (visible, thought) = split.push("hello <thi");
        assert_eq!(visible, "hello ");
        assert!(thought.is_empty());
        let (visible, thought) = split.push("nk>secret</think> world");
        assert_eq!(thought, "secret");
        assert_eq!(visible, " world");
        let (visible, thought) = split.finish();
        assert!(visible.is_empty() && thought.is_empty());
        sampling.reasoning_effort = Some(crate::config::ReasoningEffort::High);
        let streamed = openai_payload("hermes-agent", "", &[], sampling.clone(), true);
        assert_eq!(streamed["stream_options"]["include_usage"], json!(true));
        let openai = openai_payload("hermes-agent", "", &[], sampling.clone(), false);
        assert_eq!(openai["reasoning_effort"], json!("high"));
        let hermes = with_hermes_options(openai, "http://127.0.0.1:8642/v1", sampling.clone());
        assert_eq!(hermes["model_options"]["reasoning_effort"], json!("high"));
        let plain = with_hermes_options(
            openai_payload("coder", "", &[], sampling.clone(), false),
            "http://127.0.0.1:11434/v1",
            sampling.clone(),
        );
        assert!(plain.get("model_options").is_none());
        assert!(openai_payload("coder", "", &[], sampling.clone(), false)
            .get("tools")
            .is_none());
        let mut offered = sampling;
        offered.offer_tools = true;
        assert!(openai_payload("coder", "", &[], offered, false)
            .get("tools")
            .is_some());
    }

    #[test]
    fn openai_model_list_keeps_the_smallest_window() {
        let v = json!({"data":[{"id":"coder","context_window":52224,"max_model_len":60000}]});
        let rows = openai_model_windows(&v);
        assert_eq!(rows, vec![("coder".into(), Some(52224))]);
        let bare = json!({"data":[{"id":"coder"}]});
        assert_eq!(openai_model_windows(&bare), vec![("coder".into(), None)]);
    }

    #[tokio::test]
    async fn openai_stream_against_local_server() {
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                let body = concat!(
                    "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"po\"}}]}\n\n",
                    "data: {\"choices\":[{\"delta\":{\"content\":\"ng\",\"reasoning\":\"ok\"}}]}\n\n",
                    "data: [DONE]\n\n"
                );
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(body))
                    .unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let http = Client::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let text = openai_stream(
            &http,
            &format!("http://{addr}"),
            "",
            "demo",
            "system",
            &[ChatTurn {
                role: "user".into(),
                text: "ping".into(),
                attachments: vec![],
                tool_calls: vec![],
                tool_call_id: String::new(),
            }],
            Duration::from_secs(5),
            Sampling::default(),
            &tx,
        )
        .await
        .unwrap();
        assert_eq!(text, "pong");
        let mut saw_thought = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, StreamEvent::Thought { .. }) {
                saw_thought = true;
            }
        }
        assert!(saw_thought);
    }

    fn push_chars(split: &mut ThinkSplit, text: &str, visible: &mut String, thought: &mut String) {
        for ch in text.chars() {
            let mut buf = [0u8; 4];
            let (piece, rest) = split.push(ch.encode_utf8(&mut buf));
            visible.push_str(&piece);
            thought.push_str(&rest);
        }
    }

    fn push_utf8_bytes(
        split: &mut ThinkSplit,
        text: &str,
        visible: &mut String,
        thought: &mut String,
    ) {
        let mut pending = Vec::new();
        for byte in text.as_bytes() {
            pending.push(*byte);
            if let Ok(piece) = std::str::from_utf8(&pending) {
                let owned = piece.to_string();
                pending.clear();
                let (out, rest) = split.push(&owned);
                visible.push_str(&out);
                thought.push_str(&rest);
            }
        }
        assert!(pending.is_empty(), "incomplete utf-8 leftover");
    }

    fn finish_split(split: &mut ThinkSplit, visible: &mut String, thought: &mut String) {
        let (out, rest) = split.finish();
        visible.push_str(&out);
        thought.push_str(&rest);
    }

    #[test]
    fn think_split_streams_unicode_one_char_and_one_byte_at_a_time() {
        let samples = [
            "Привет, мир — кириллица",
            "你好世界，思考一下",
            "こんにちは世界。考える",
            "Xin chào thế giới — tiếng Việt",
            "Hello, world — mixed Привет 你好 こんにちは Xin chào",
        ];
        for sample in samples {
            let mut split = ThinkSplit::default();
            let mut visible = String::new();
            let mut thought = String::new();
            push_chars(&mut split, sample, &mut visible, &mut thought);
            finish_split(&mut split, &mut visible, &mut thought);
            assert_eq!(visible, sample, "chars: {sample}");
            assert!(thought.is_empty(), "chars thought: {sample}");

            let mut split = ThinkSplit::default();
            let mut visible = String::new();
            let mut thought = String::new();
            push_utf8_bytes(&mut split, sample, &mut visible, &mut thought);
            finish_split(&mut split, &mut visible, &mut thought);
            assert_eq!(visible, sample, "bytes: {sample}");
            assert!(thought.is_empty(), "bytes thought: {sample}");
        }
    }

    #[test]
    fn think_split_holds_an_incomplete_tag_across_unicode_chunks() {
        let first = "Hello, world — <thi";
        let second = "nk> секрет 思考 考え suy nghĩ </think> ответ 答案 答え trả lời";
        let mut split = ThinkSplit::default();
        let mut visible = String::new();
        let mut thought = String::new();
        push_chars(&mut split, first, &mut visible, &mut thought);
        assert_eq!(visible, "Hello, world — ");
        assert!(thought.is_empty());
        push_chars(&mut split, second, &mut visible, &mut thought);
        finish_split(&mut split, &mut visible, &mut thought);
        assert_eq!(visible, "Hello, world —  ответ 答案 答え trả lời");
        assert_eq!(thought, " секрет 思考 考え suy nghĩ ");

        let mut split = ThinkSplit::default();
        let mut visible = String::new();
        let mut thought = String::new();
        push_utf8_bytes(&mut split, first, &mut visible, &mut thought);
        assert_eq!(visible, "Hello, world — ");
        push_utf8_bytes(&mut split, second, &mut visible, &mut thought);
        finish_split(&mut split, &mut visible, &mut thought);
        assert_eq!(visible, "Hello, world —  ответ 答案 答え trả lời");
        assert_eq!(thought, " секрет 思考 考え suy nghĩ ");
    }

    #[test]
    fn think_split_finish_keeps_an_incomplete_trailing_tag() {
        let mut split = ThinkSplit::default();
        let (visible, thought) = split.push("Привет <thi");
        assert_eq!(visible, "Привет ");
        assert!(thought.is_empty());
        let (visible, thought) = split.finish();
        assert_eq!(visible, "<thi");
        assert!(thought.is_empty());
    }
}
