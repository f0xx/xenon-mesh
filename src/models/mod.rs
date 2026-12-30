//! Model providers.
//!
//! `openai` speaks the OpenAI chat-completions and embeddings HTTP API.
//! That is the portable path for Ollama `/v1`, vLLM, llama.cpp, and any
//! server that publishes the same routes in an OpenAPI document.
//! `ollama` speaks the native `/api/chat` and `/api/tags` routes.
//! `gemini` keeps the original Generative Language API.
//! `auto` probes an OpenAPI document, then those well-known routes.

mod gemini;
mod google;
mod remote;
mod script;

use crate::config::{AppConfig, GeminiSection, ProviderConfig, Sampling};
use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, RwLock};
use tracing::warn;

pub use remote::detect_kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConcreteKind {
    Gemini,
    OpenAi,
    Ollama,
    Google,
    Script,
}

impl ConcreteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gemini => "gemini",
            Self::OpenAi => "openai",
            Self::Ollama => "ollama",
            Self::Google => "google",
            Self::Script => "script",
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Attachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ChatTurn {
    pub role: String,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub tool_calls: Vec<crate::tools::ToolCall>,
    #[serde(default)]
    pub tool_call_id: String,
}

impl ChatTurn {
    pub fn plain(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            text: text.into(),
            ..Self::default()
        }
    }
}

use serde::Deserialize;

#[derive(Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum StreamEvent {
    Status {
        text: String,
        #[serde(default)]
        model: String,
    },
    Thought {
        text: String,
        #[serde(default)]
        model: String,
    },
    Delta {
        text: String,
        #[serde(default)]
        model: String,
    },
    Done {
        model_used: String,
        #[serde(default)]
        model: String,
        /// The call failed. `model_used` is still the model that was asked.
        #[serde(default)]
        failed: bool,
    },
    Saved {
        seq: u64,
        /// Set when the reply was stored in a thread of its own.
        #[serde(default)]
        thread: String,
        #[serde(default)]
        model: String,
        /// True for the last reply when several models were asked together.
        #[serde(default = "default_true")]
        last: bool,
    },
    /// The page could not be fetched by the daemon. The UI opens it.
    Browse { url: String, text: String },
    /// Native tool calls assembled from the finished stream.
    Calls {
        calls: Vec<crate::tools::ToolCall>,
        #[serde(default)]
        model: String,
    },
    /// Whether this request included a non-empty OpenAI `tools` array.
    Offer {
        tools: bool,
        #[serde(default)]
        model: String,
    },
    /// Streamed native tool-call name or argument text. Not stored as the reply.
    Tool {
        text: String,
        #[serde(default)]
        model: String,
    },
    /// Token counts from the provider usage block, or from the finished stream.
    Meter {
        #[serde(default)]
        prompt_tokens: u32,
        #[serde(default)]
        completion_tokens: u32,
        #[serde(default)]
        thought_tokens: u32,
        #[serde(default)]
        cached_tokens: u32,
        #[serde(default)]
        prompt_eval_ns: u64,
        #[serde(default)]
        eval_ns: u64,
        #[serde(default)]
        model: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelChoice {
    pub id: String,
    pub provider: String,
    pub host: String,
    pub model: String,
    pub label: String,
    pub kind: String,
    pub coding_rank: i32,
    /// The hub holds the API key and performs the call. Nodes select the model
    /// and send the completion to the hub.
    #[serde(default)]
    pub proxied: bool,
    /// Discovered context window. Omitted when the server did not publish one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// True when this catalog row is a cloud provider. The chat tools
    /// checkbox stays hidden for those rows.
    #[serde(default)]
    pub cloud: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProbeReport {
    pub kind: String,
    pub suggested_default: String,
    pub models: Vec<ProbeModel>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProbeModel {
    pub name: String,
    pub coding_rank: i32,
}

#[derive(Clone)]
struct ProviderState {
    id: String,
    host: String,
    kind: ConcreteKind,
    configured_kind: String,
    base_url: String,
    api_key_env: String,
    chat_model: String,
    embed_model: String,
    models: Vec<String>,
    coding_bias: bool,
    timeout: Duration,
    openapi_url: String,
    discover: bool,
    command: Vec<String>,
    user_agent: String,
    api_key: String,
    sampling: Sampling,
    windows: HashMap<String, u32>,
    tool_protocol: String,
    tool_probe_ttl_s: u64,
    status_poll_path: String,
    proxied: bool,
    /// Reachable only on this node. The menu id is `{node}/{model}`.
    node_local: bool,
    /// Other nodes reach this provider through the owning daemon.
    exported: bool,
}

fn default_true() -> bool {
    true
}

struct ModelState {
    providers: Vec<ProviderState>,
    default_ref: String,
    embed_provider: String,
    system_prompt: String,
    model_sampling: HashMap<String, Sampling>,
    node_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelStatus {
    pub id: String,
    /// `up`, `down`, or `unknown`.
    pub status: String,
}

pub struct ModelHub {
    http: Client,
    embed_blocked: AtomicBool,
    inner: RwLock<ModelState>,
    status_cache: Mutex<Option<(Instant, Vec<ModelStatus>)>>,
    pub tools: crate::tools::CapabilityCache,
    status_windows: Mutex<HashMap<String, u32>>,
}

pub fn coding_rank(name: &str) -> i32 {
    let n = name.to_ascii_lowercase();
    let mut score = 0;
    if n.contains("coder") {
        score += 100;
    } else if n.contains("code") {
        score += 50;
    }
    if n.contains("instruct") {
        score += 10;
    }
    if n.contains("reason") || n.contains("think") || n.contains("-r1") {
        score += 5;
    }
    score
}

/// Exact `provider/model` wins over an exact model name.
pub fn sampling_for_model(map: &HashMap<String, Sampling>, model_ref: &str) -> Sampling {
    let name = model_ref
        .rsplit_once('/')
        .map(|(_, n)| n)
        .unwrap_or(model_ref);
    let mut best: Option<(u32, Sampling)> = None;
    for (key, sampling) in map {
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        let rank = if model_ref.eq_ignore_ascii_case(key) {
            2_000 + key.len() as u32
        } else if name.eq_ignore_ascii_case(key) {
            1_000 + key.len() as u32
        } else {
            0
        };
        if rank > 0 && best.as_ref().map(|(have, _)| rank > *have).unwrap_or(true) {
            best = Some((rank, sampling.clone()));
        }
    }
    best.map(|(_, sampling)| sampling).unwrap_or_default()
}

pub fn pick_coding_model(names: &[String]) -> Option<String> {
    names
        .iter()
        .max_by_key(|n| (coding_rank(n), Reverse(n.len())))
        .cloned()
}

/// A stored author is a person when it is not a model id.
/// Model ids look like `provider/model`. Older rows used `user`.
pub fn is_human_role(role: &str) -> bool {
    let role = role.trim();
    !role.is_empty()
        && role != "system"
        && role != "assistant"
        && role != "model"
        && role != "bot"
        && role != "error"
        && role != "deploy"
        && role != "notice"
        && !role.contains('/')
}

pub fn map_role(kind: ConcreteKind, role: &str) -> &'static str {
    let user = is_human_role(role);
    match kind {
        ConcreteKind::Gemini => {
            if user {
                "user"
            } else {
                "model"
            }
        }
        _ => {
            if user {
                "user"
            } else {
                "assistant"
            }
        }
    }
}

pub fn should_fallback(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    if e.contains("status=401") || e.contains("status=403") || e.contains("api key") {
        return false;
    }
    if e.contains("error sending request")
        || e.contains("connection refused")
        || e.contains("tcp connect")
    {
        return false;
    }
    e.contains("status=404")
        || e.contains("status=408")
        || e.contains("status=429")
        || e.contains("status=5")
        || e.contains("not found")
        || e.contains("overloaded")
        || e.contains("unavailable")
        || e.contains("high demand")
        || e.contains("timed out")
        || e.contains("timeout")
}

fn parse_kind(kind: &str) -> Option<ConcreteKind> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "gemini" => Some(ConcreteKind::Gemini),
        "openai" | "openapi" | "openai-compat" => Some(ConcreteKind::OpenAi),
        "ollama" => Some(ConcreteKind::Ollama),
        "google" | "web" => Some(ConcreteKind::Google),
        "script" => Some(ConcreteKind::Script),
        _ => None,
    }
}

fn legacy_gemini(g: &GeminiSection) -> ProviderConfig {
    ProviderConfig {
        id: "gemini".into(),
        kind: "gemini".into(),
        api_key_env: g.api_key_env.clone(),
        chat_model: g.chat_model.clone(),
        embed_model: g.embed_model.clone(),
        models: g.available_models.clone(),
        discover: false,
        coding_bias: false,
        timeout_secs: 120,
        ..ProviderConfig::default()
    }
}

pub fn providers_from_config(cfg: &AppConfig) -> Vec<ProviderConfig> {
    let mut list = if !cfg.models.providers.is_empty() {
        cfg.models.providers.clone()
    } else {
        let routed = cfg
            .node
            .master_http
            .as_deref()
            .is_some_and(|url| !url.trim().is_empty());
        if routed {
            Vec::new()
        } else {
            vec![legacy_gemini(&cfg.gemini)]
        }
    };
    let base = cfg.models.sampling.clone();
    for provider in &mut list {
        provider.sampling = base.clone().overlay(provider.sampling.clone());
    }
    list
}

impl ProviderState {
    fn from_config(cfg: &ProviderConfig) -> Self {
        let configured = cfg.kind.clone();
        let kind = parse_kind(&configured).unwrap_or(ConcreteKind::OpenAi);
        let host = if cfg.host.trim().is_empty() {
            cfg.id.clone()
        } else {
            cfg.host.clone()
        };
        Self {
            id: cfg.id.clone(),
            host,
            kind,
            configured_kind: configured,
            base_url: cfg.base_url.clone(),
            api_key_env: cfg.api_key_env.clone(),
            chat_model: cfg.chat_model.clone(),
            embed_model: cfg.embed_model.clone(),
            models: cfg.models.clone(),
            coding_bias: cfg.coding_bias,
            timeout: Duration::from_secs(cfg.timeout_secs.max(1)),
            openapi_url: cfg.openapi_url.clone(),
            discover: cfg.discover,
            command: cfg.command.clone(),
            user_agent: cfg.user_agent.clone(),
            api_key: {
                let key = cfg.api_key.trim();
                if key.is_empty() || key.starts_with("PASTE_") {
                    String::new()
                } else {
                    key.to_string()
                }
            },
            sampling: cfg.sampling.clone(),
            windows: HashMap::new(),
            tool_protocol: cfg.tool_protocol.clone(),
            tool_probe_ttl_s: cfg.tool_probe_ttl_s,
            status_poll_path: cfg.status_poll_path.clone(),
            proxied: cfg.kind == "gemini" || cfg.base_url.starts_with("https://"),
            node_local: cfg.id == "hermes" || crate::hermes::is_loopback_hermes(&cfg.base_url),
            exported: cfg.exported
                || cfg.id == "hermes"
                || crate::hermes::is_loopback_hermes(&cfg.base_url)
                || loopback_openai(&cfg.kind, &cfg.base_url),
        }
    }

    fn host_label(&self) -> &str {
        &self.host
    }

    fn serves(&self, model: &str) -> bool {
        self.chat_model == model || self.models.iter().any(|m| m == model)
    }

    fn key(&self) -> String {
        if !self.api_key_env.trim().is_empty() {
            if let Ok(value) = std::env::var(&self.api_key_env) {
                if !value.trim().is_empty() {
                    return value;
                }
            }
        }
        self.api_key.clone()
    }
}

fn is_loopback_url(base_url: &str) -> bool {
    let base = base_url.to_ascii_lowercase();
    base.contains("127.0.0.1") || base.contains("localhost") || base.contains("[::1]")
}

/// A loopback OpenAI server is reachable only on this node. Loopback Ollama
/// stays local to the existing host catalog and is not exported again.
fn loopback_openai(kind: &str, base_url: &str) -> bool {
    if !is_loopback_url(base_url) || base_url.contains(":11434") {
        return false;
    }
    matches!(
        kind.to_ascii_lowercase().as_str(),
        "openai" | "openapi" | "openai-compat" | "auto" | ""
    )
}

/// Catalog id shown on a reply. A node-local Hermes provider is `hermes`,
/// but the reply has to keep the node id or two Hermes seats collapse into one.
fn shown_model_id(provider: &ProviderState, node_id: &str, model: &str) -> String {
    if provider.node_local && !node_id.is_empty() {
        crate::hermes::catalog_id(node_id, model)
    } else {
        format!("{}/{}", provider.id, model)
    }
}

fn split_ref<'a>(providers: &[ProviderState], requested: &'a str) -> (&'a str, &'a str) {
    if let Some((prov, model)) = requested.split_once('/') {
        if !model.is_empty() && providers.iter().any(|p| p.id == prov) {
            return (prov, model);
        }
    }
    ("", requested)
}

fn candidates(provider: &ProviderState, model: &str) -> Vec<String> {
    // A named model stays that model. Swapping in a sibling after a 500 loaded
    // a second large model onto a full GPU and answered as someone the user
    // did not select. `provider` is kept so a future explicit fallback policy
    // still sees the catalog.
    let _ = provider;
    vec![model.to_string()]
}

impl ModelHub {
    pub fn from_config(cfg: &AppConfig) -> Result<Arc<Self>> {
        let providers: Vec<ProviderState> = providers_from_config(cfg)
            .iter()
            .map(ProviderState::from_config)
            .collect();
        let default_ref = if !cfg.models.default.trim().is_empty() {
            cfg.models.default.clone()
        } else if let Some(p) = providers.iter().find(|p| !p.chat_model.is_empty()) {
            format!("{}/{}", p.id, p.chat_model)
        } else {
            String::new()
        };
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| Client::new());
        Ok(Arc::new(Self {
            http,
            embed_blocked: AtomicBool::new(false),
            status_cache: Mutex::new(None),
            tools: crate::tools::CapabilityCache::default(),
            status_windows: Mutex::new(HashMap::new()),
            inner: RwLock::new(ModelState {
                providers,
                default_ref,
                embed_provider: cfg.models.embed_provider.clone(),
                system_prompt: cfg.models.system_prompt.clone(),
                model_sampling: cfg.models.model_sampling.clone(),
                node_id: String::new(),
            }),
        }))
    }

    pub async fn set_node(&self, node_id: &str) {
        self.inner.write().await.node_id = node_id.to_string();
    }

    pub async fn add_provider(&self, cfg: crate::config::ProviderConfig) {
        let mut state = self.inner.write().await;
        if state.providers.iter().any(|provider| provider.id == cfg.id) {
            return;
        }
        let mut provider = ProviderState::from_config(&cfg);
        provider.sampling = cfg.sampling.clone();
        state.providers.push(provider);
    }

    pub async fn can_serve(&self, model_ref: &str) -> bool {
        let state = self.inner.read().await;
        match Self::resolve(&state, model_ref) {
            // A node id is also the Ollama provider id. `creative/hermes-agent`
            // must not count as served just because provider `creative` exists.
            Ok((provider, model)) => provider.serves(&model),
            Err(_) => false,
        }
    }

    pub async fn exported_ids(&self) -> Vec<String> {
        let exported: Vec<String> = self
            .inner
            .read()
            .await
            .providers
            .iter()
            .filter(|provider| provider.exported || provider.node_local)
            .map(|provider| provider.id.clone())
            .collect();
        self.model_choices()
            .await
            .into_iter()
            .filter(|choice| exported.iter().any(|id| id == &choice.provider))
            .map(|choice| choice.id)
            .collect()
    }

    pub async fn default_model(&self) -> String {
        self.inner.read().await.default_ref.clone()
    }

    pub async fn embeddings_configured(&self) -> bool {
        let g = self.inner.read().await;
        !self.embed_blocked.load(Ordering::Relaxed)
            && g.providers.iter().any(|p| !p.embed_model.is_empty())
    }

    pub async fn model_choices(&self) -> Vec<ModelChoice> {
        let g = self.inner.read().await;
        let mut out = Vec::new();
        for p in &g.providers {
            let mut names = p.models.clone();
            if !p.chat_model.is_empty() && !names.contains(&p.chat_model) {
                names.insert(0, p.chat_model.clone());
            }
            for model in names {
                let host = p.host_label().to_string();
                let id = if p.node_local && !g.node_id.is_empty() {
                    crate::hermes::catalog_id(&g.node_id, &model)
                } else {
                    format!("{}/{}", p.id, model)
                };
                out.push(ModelChoice {
                    id,
                    provider: p.id.clone(),
                    label: format!("{model} : {host}"),
                    host,
                    kind: p.kind.as_str().into(),
                    coding_rank: coding_rank(&model),
                    proxied: p.proxied,
                    context_window: p.windows.get(&model).copied(),
                    cloud: false,
                    model,
                });
            }
        }
        out.sort_by(|a, b| {
            b.coding_rank
                .cmp(&a.coding_rank)
                .then_with(|| a.model.cmp(&b.model))
                .then_with(|| a.host.cmp(&b.host))
        });
        out
    }

    pub async fn discover(&self) -> Result<()> {
        let snapshot = self.inner.read().await.providers.clone();
        let mut updated = Vec::with_capacity(snapshot.len());
        for mut p in snapshot {
            let unresolved = parse_kind(&p.configured_kind).is_none();
            if unresolved || p.discover {
                match detect_kind(&self.http, &p.base_url, &p.openapi_url).await {
                    Ok(kind) => p.kind = kind,
                    Err(err) => {
                        if unresolved {
                            warn!("provider {} kind probe failed: {err}", p.id);
                        }
                    }
                }
            }
            if p.discover
                && p.kind != ConcreteKind::Gemini
                && p.kind != ConcreteKind::Google
                && p.kind != ConcreteKind::Script
            {
                let listed = match p.kind {
                    ConcreteKind::OpenAi => {
                        match remote::openai_list_windows(&self.http, &p.base_url, &p.key()).await {
                            Ok(rows) => {
                                p.windows = rows
                                    .iter()
                                    .filter_map(|(id, window)| window.map(|n| (id.clone(), n)))
                                    .collect();
                                Ok(rows.into_iter().map(|(id, _)| id).collect())
                            }
                            Err(err) => Err(err),
                        }
                    }
                    ConcreteKind::Ollama => {
                        remote::ollama_list_models(&self.http, &p.base_url).await
                    }
                    ConcreteKind::Gemini | ConcreteKind::Google | ConcreteKind::Script => {
                        Ok(Vec::new())
                    }
                };
                match listed {
                    Ok(ids) if !ids.is_empty() => {
                        let configured = p.models.clone();
                        let mut models = Vec::new();
                        if !p.chat_model.is_empty() {
                            models.push(p.chat_model.clone());
                        }
                        for id in ids {
                            if !models.contains(&id) {
                                models.push(id);
                            }
                        }
                        // Keep a configured name the host did not list, so the
                        // menu can mark it unavailable instead of hiding it.
                        for id in configured {
                            if !id.is_empty() && !models.contains(&id) {
                                models.push(id);
                            }
                        }
                        p.models = models;
                    }
                    Ok(_) => {}
                    Err(err) => warn!("provider {} model discovery failed: {err}", p.id),
                }
            }
            if p.chat_model.is_empty() && p.coding_bias {
                if let Some(best) = pick_coding_model(&p.models) {
                    p.chat_model = best;
                }
            }
            updated.push(p);
        }

        let mut g = self.inner.write().await;
        g.providers = updated;
        if g.default_ref.trim().is_empty() {
            if let Some(p) = g.providers.iter().find(|p| !p.chat_model.is_empty()) {
                g.default_ref = format!("{}/{}", p.id, p.chat_model);
            }
        }
        Ok(())
    }

    fn resolve(state: &ModelState, requested: &str) -> Result<(ProviderState, String)> {
        let requested = if requested.trim().is_empty() {
            state.default_ref.as_str()
        } else {
            requested
        };
        if requested.is_empty() {
            bail!("no model configured");
        }
        if let Some(model_name) = requested
            .strip_prefix(&format!("{}/", state.node_id))
            .filter(|_| !state.node_id.is_empty())
        {
            if let Some(provider) = state
                .providers
                .iter()
                .find(|provider| provider.node_local && provider.serves(model_name))
            {
                return Ok((provider.clone(), model_name.to_string()));
            }
        }
        let (prov_id, model_name) = split_ref(&state.providers, requested);
        let provider = if prov_id.is_empty() {
            let hits: Vec<_> = state
                .providers
                .iter()
                .filter(|p| p.serves(model_name))
                .collect();
            match hits.len() {
                1 => hits[0].clone(),
                n if n > 1 => {
                    let hosts: Vec<_> = hits.iter().map(|p| p.host_label()).collect();
                    bail!(
                        "model '{model_name}' is served by more than one host ({}); choose host/model",
                        hosts.join(", ")
                    );
                }
                _ if state.providers.len() == 1 => state.providers[0].clone(),
                _ => bail!("no model providers configured"),
            }
        } else {
            state
                .providers
                .iter()
                .find(|p| p.id == prov_id)
                .context("unknown model provider")?
                .clone()
        };
        let model = if model_name.is_empty() {
            provider.chat_model.clone()
        } else {
            model_name.to_string()
        };
        if model.is_empty() {
            bail!("provider {} has no chat model", provider.id);
        }
        Ok((provider, model))
    }

    pub async fn embed_text(&self, text: &str) -> Result<Vec<f32>> {
        if text.trim().is_empty() || self.embed_blocked.load(Ordering::Relaxed) {
            return Ok(Vec::new());
        }
        let g = self.inner.read().await;
        let Some((provider, model)) = embed_target(&g) else {
            return Ok(Vec::new());
        };
        drop(g);
        let result = match provider.kind {
            ConcreteKind::Gemini => {
                gemini::embed(&self.http, &provider.key(), &model, text, provider.timeout).await
            }
            ConcreteKind::OpenAi => {
                remote::openai_embed(
                    &self.http,
                    &provider.base_url,
                    &provider.key(),
                    &model,
                    text,
                    provider.timeout,
                )
                .await
            }
            ConcreteKind::Ollama => {
                remote::ollama_embed(
                    &self.http,
                    &provider.base_url,
                    &model,
                    text,
                    provider.timeout,
                )
                .await
            }
            ConcreteKind::Google | ConcreteKind::Script => Ok(Vec::new()),
        };
        match result {
            Ok(v) => Ok(v),
            Err(err) => {
                let msg = err.to_string().to_ascii_lowercase();
                if msg.contains("embedding") {
                    if !self.embed_blocked.swap(true, Ordering::Relaxed) {
                        warn!("embeddings unavailable, using lexical retrieval ({err})");
                    }
                    Ok(Vec::new())
                } else {
                    Err(err)
                }
            }
        }
    }

    pub async fn generate(
        &self,
        model_ref: &str,
        system_ctx: &str,
        turns: &[ChatTurn],
    ) -> Result<String> {
        self.generate_sampled(model_ref, system_ctx, turns, Sampling::default())
            .await
    }

    pub async fn generate_sampled(
        &self,
        model_ref: &str,
        system_ctx: &str,
        turns: &[ChatTurn],
        sampling: Sampling,
    ) -> Result<String> {
        self.complete(
            model_ref,
            system_ctx,
            turns,
            sampling,
            Sampling::default(),
            None,
        )
        .await
        .map(|(text, _)| text)
    }

    pub async fn stream_sampled(
        &self,
        model_ref: &str,
        system_ctx: &str,
        turns: &[ChatTurn],
        sampling: Sampling,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(String, String)> {
        self.complete(
            model_ref,
            system_ctx,
            turns,
            sampling,
            Sampling::default(),
            Some(tx),
        )
        .await
    }

    /// Ask each provider whether the names in the menu are actually served.
    /// A successful list that omits the name is `down`. A failed probe is `unknown`.
    pub async fn discovered_window(&self, model_ref: &str) -> Option<u32> {
        let state = self.inner.read().await;
        let (provider, model) = Self::resolve(&state, model_ref).ok()?;
        provider.windows.get(&model).copied()
    }

    pub fn note_status_window(&self, model_ref: &str, window: u32) {
        if window == 0 {
            return;
        }
        if let Ok(mut guard) = self.status_windows.lock() {
            guard.insert(model_ref.to_string(), window);
        }
    }

    pub fn status_window(&self, model_ref: &str) -> Option<u32> {
        self.status_windows
            .lock()
            .ok()
            .and_then(|guard| guard.get(model_ref).copied())
    }

    pub async fn provider_endpoint(&self, model_ref: &str) -> Option<(String, String, String)> {
        let state = self.inner.read().await;
        let (provider, _) = Self::resolve(&state, model_ref).ok()?;
        let path = provider
            .sampling
            .status_poll_path
            .clone()
            .unwrap_or_else(|| provider.status_poll_path.clone());
        Some((provider.base_url.clone(), provider.id.clone(), path))
    }

    pub async fn availability(&self) -> Vec<ModelStatus> {
        if let Ok(cache) = self.status_cache.lock() {
            if let Some((at, rows)) = cache.as_ref() {
                if at.elapsed() < Duration::from_secs(30) {
                    return rows.clone();
                }
            }
        }
        let before: Vec<Vec<String>> = self
            .inner
            .read()
            .await
            .providers
            .iter()
            .map(|p| p.models.clone())
            .collect();
        let _ = self.discover().await;
        let after: Vec<Vec<String>> = self
            .inner
            .read()
            .await
            .providers
            .iter()
            .map(|p| p.models.clone())
            .collect();
        if before != after {
            self.tools.bump();
        }
        let providers = self.inner.read().await.providers.clone();
        let mut out = Vec::new();
        for provider in providers {
            let mut names = provider.models.clone();
            if !provider.chat_model.is_empty() && !names.contains(&provider.chat_model) {
                names.insert(0, provider.chat_model.clone());
            }
            if !provider.embed_model.is_empty() && !names.contains(&provider.embed_model) {
                names.push(provider.embed_model.clone());
            }
            let live = probe_names(&self.http, &provider).await;
            for model in names {
                let status = match &live {
                    None => "unknown",
                    Some(listed) if name_listed(&model, listed) => "up",
                    Some(_) => "down",
                };
                let node = self.inner.read().await.node_id.clone();
                let id = if provider.node_local && !node.is_empty() {
                    crate::hermes::catalog_id(&node, &model)
                } else {
                    format!("{}/{}", provider.id, model)
                };
                out.push(ModelStatus {
                    id,
                    status: status.into(),
                });
            }
        }
        if let Ok(mut cache) = self.status_cache.lock() {
            *cache = Some((Instant::now(), out.clone()));
        }
        out
    }

    pub async fn stream_chat(
        &self,
        model_ref: &str,
        system_ctx: &str,
        turns: &[ChatTurn],
        under: Sampling,
        over: Sampling,
        tx: mpsc::Sender<StreamEvent>,
    ) -> Result<(String, String)> {
        self.complete(model_ref, system_ctx, turns, under, over, Some(tx))
            .await
    }

    pub async fn distill(&self, text: &str) -> Result<String> {
        let sys = "Extract strict technical invariants and code conventions as a concise list of at most 10 lines.";
        let turns = [ChatTurn {
            role: "user".into(),
            text: text.into(),
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        }];
        self.generate("", sys, &turns).await
    }

    async fn complete(
        &self,
        model_ref: &str,
        system_ctx: &str,
        turns: &[ChatTurn],
        under: Sampling,
        over: Sampling,
        tx: Option<mpsc::Sender<StreamEvent>>,
    ) -> Result<(String, String)> {
        // Snapshot provider state and drop the lock before any HTTP await.
        // Concurrent chats must not queue behind each other here.
        let state = self.inner.read().await;
        let (mut provider, model) = Self::resolve(&state, model_ref)?;
        let extra = state.system_prompt.clone();
        let node_id = state.node_id.clone();
        provider.sampling = under
            .overlay(provider.sampling.clone())
            .overlay(sampling_for_model(&state.model_sampling, model_ref))
            .overlay(over);
        if provider.sampling.max_tokens.unwrap_or(0) == 0 {
            let discovered = provider.windows.get(&model).copied();
            let window =
                crate::tools::effective_window(&model, provider.sampling.num_ctx, discovered);
            let mut prompt_chars = system_ctx.chars().count();
            for turn in turns {
                prompt_chars = prompt_chars.saturating_add(turn.text.chars().count());
            }
            let prompt_tokens = (prompt_chars as u32).div_ceil(4).max(1);
            provider.sampling.max_tokens =
                Some(crate::tools::completion_cap(window, prompt_tokens));
        }
        let actual_kind =
            if provider.kind == ConcreteKind::OpenAi && remote::ollama_base(&provider.base_url) {
                ConcreteKind::Ollama
            } else {
                provider.kind
            };
        let protocol = provider
            .sampling
            .tool_protocol
            .clone()
            .unwrap_or_else(|| provider.tool_protocol.clone());
        let allow = provider.sampling.allow_tools.unwrap_or(true);
        let ttl = std::time::Duration::from_secs(
            provider
                .sampling
                .tool_probe_ttl_s
                .unwrap_or(provider.tool_probe_ttl_s)
                .max(1),
        );
        let cached = self
            .tools
            .get(&provider.id, &model, actual_kind.as_str(), ttl);
        provider.sampling.offer_tools = allow
            && actual_kind == ConcreteKind::OpenAi
            && protocol != "fence"
            && protocol != "off"
            && cached != crate::tools::ToolMode::Fence
            && (protocol == "native"
                || protocol == "auto"
                || cached == crate::tools::ToolMode::Native);
        if protocol == "off" || !allow {
            provider.sampling.offer_tools = false;
        }
        drop(state);
        let (system_ctx, use_config) = match system_ctx.strip_prefix("@@PROMPT@@\n") {
            Some(rest) => (rest, false),
            None => (system_ctx, true),
        };
        let system = if use_config && !extra.trim().is_empty() {
            format!("{extra}\n\n{system_ctx}")
        } else {
            system_ctx.to_string()
        };
        let mut last_err = String::new();
        let list = candidates(&provider, &model);
        for (idx, m) in list.iter().enumerate() {
            if let Some(tx) = &tx {
                let _ = tx
                    .send(StreamEvent::Status {
                        text: format!("Awaiting {m} : {}...", provider.host_label()),
                        model: String::new(),
                    })
                    .await;
            }
            if let Some(tx) = &tx {
                let _ = tx
                    .send(StreamEvent::Offer {
                        tools: provider.sampling.offer_tools,
                        model: String::new(),
                    })
                    .await;
            }
            let mut result = self.one(&provider, m, &system, turns, tx.as_ref()).await;
            if let Err(err) = &result {
                let detail = err.to_string();
                if provider.sampling.offer_tools
                    && crate::tools::tool_field_error(&detail)
                    && !crate::tools::context_error(&detail)
                {
                    self.tools
                        .put(&provider.id, m, "openai", crate::tools::ToolMode::Fence);
                    provider.sampling.offer_tools = false;
                    if let Some(tx) = &tx {
                        let _ = tx
                            .send(StreamEvent::Offer {
                                tools: false,
                                model: String::new(),
                            })
                            .await;
                    }
                    result = self.one(&provider, m, &system, turns, tx.as_ref()).await;
                }
            }
            match result {
                Ok(text)
                    if (!text.trim().is_empty() && text.trim() != "</think>")
                        || provider.sampling.offer_tools =>
                {
                    let used = shown_model_id(&provider, &node_id, m);
                    if let Some(tx) = &tx {
                        let _ = tx
                            .send(StreamEvent::Done {
                                model_used: used.clone(),
                                model: String::new(),
                                failed: false,
                            })
                            .await;
                    }
                    return Ok((text, used));
                }
                Ok(text) => {
                    last_err = format!(
                        "{m} returned an empty reply (visible chars {}, raw preview {:?})",
                        text.trim().chars().count(),
                        text.chars().take(80).collect::<String>()
                    );
                    warn!(
                        model = %m,
                        provider = %provider.id,
                        visible_chars = text.trim().chars().count(),
                        "model returned an empty reply"
                    );
                    break;
                }
                Err(err) => {
                    last_err = err.to_string();
                    warn!(model = %m, provider = %provider.id, error = %last_err, "model call failed");
                    let more = idx + 1 < list.len() && should_fallback(&last_err);
                    if let Some(tx) = &tx {
                        if more {
                            let brief: String = last_err.chars().take(80).collect();
                            let _ = tx
                                .send(StreamEvent::Status {
                                    text: format!("{m} failed ({brief}), trying another model"),
                                    model: String::new(),
                                })
                                .await;
                        }
                    }
                    if !more {
                        break;
                    }
                }
            }
        }
        bail!(last_err)
    }

    async fn one(
        &self,
        provider: &ProviderState,
        model: &str,
        system: &str,
        turns: &[ChatTurn],
        tx: Option<&mpsc::Sender<StreamEvent>>,
    ) -> Result<String> {
        let kind =
            if provider.kind == ConcreteKind::OpenAi && remote::ollama_base(&provider.base_url) {
                ConcreteKind::Ollama
            } else {
                provider.kind
            };
        match (kind, tx) {
            (ConcreteKind::Script, tx) => {
                script::run(
                    &provider.command,
                    &provider.base_url,
                    &provider.key(),
                    model,
                    system,
                    turns,
                    provider.timeout,
                    tx,
                )
                .await
            }
            (ConcreteKind::Google, tx) => {
                google::ask(
                    &provider.command,
                    &provider.user_agent,
                    &provider.base_url,
                    turns,
                    provider.timeout,
                    tx,
                )
                .await
            }
            (ConcreteKind::Gemini, Some(tx)) => {
                gemini::stream(
                    &self.http,
                    &provider.key(),
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                    tx,
                )
                .await
            }
            (ConcreteKind::Gemini, None) => {
                gemini::generate(
                    &self.http,
                    &provider.key(),
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                )
                .await
            }
            (ConcreteKind::OpenAi, Some(tx)) => {
                remote::openai_stream(
                    &self.http,
                    &provider.base_url,
                    &provider.key(),
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                    tx,
                )
                .await
            }
            (ConcreteKind::OpenAi, None) => {
                remote::openai_generate(
                    &self.http,
                    &provider.base_url,
                    &provider.key(),
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                )
                .await
            }
            (ConcreteKind::Ollama, Some(tx)) => {
                remote::ollama_stream(
                    &self.http,
                    &provider.base_url,
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                    tx,
                )
                .await
            }
            (ConcreteKind::Ollama, None) => {
                remote::ollama_generate(
                    &self.http,
                    &provider.base_url,
                    model,
                    system,
                    turns,
                    provider.timeout,
                    provider.sampling.clone(),
                )
                .await
            }
        }
    }

    pub async fn probe(base_url: &str) -> Result<ProbeReport> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let kind = detect_kind(&http, base_url, "").await?;
        let mut models = match kind {
            ConcreteKind::OpenAi => remote::openai_list_models(&http, base_url, "").await?,
            ConcreteKind::Ollama => remote::ollama_list_models(&http, base_url).await?,
            ConcreteKind::Gemini | ConcreteKind::Google | ConcreteKind::Script => Vec::new(),
        };
        models.sort_by_key(|m| Reverse(coding_rank(m)));
        let suggested_default = models.first().cloned().unwrap_or_default();
        let models = models
            .into_iter()
            .map(|name| ProbeModel {
                coding_rank: coding_rank(&name),
                name,
            })
            .collect();
        Ok(ProbeReport {
            kind: kind.as_str().into(),
            suggested_default,
            models,
        })
    }
}

fn embed_target(state: &ModelState) -> Option<(ProviderState, String)> {
    let provider = if !state.embed_provider.is_empty() {
        state
            .providers
            .iter()
            .find(|p| p.id == state.embed_provider)?
    } else {
        state.providers.iter().find(|p| !p.embed_model.is_empty())?
    };
    if provider.embed_model.is_empty() {
        None
    } else {
        Some((provider.clone(), provider.embed_model.clone()))
    }
}

/// `None` means the probe did not get a list. `Some` is the live names.
async fn probe_names(http: &Client, provider: &ProviderState) -> Option<Vec<String>> {
    if provider.proxied {
        return None;
    }
    match provider.kind {
        ConcreteKind::Ollama => remote::ollama_list_models(http, &provider.base_url)
            .await
            .ok(),
        ConcreteKind::OpenAi => {
            remote::openai_list_models(http, &provider.base_url, &provider.key())
                .await
                .ok()
        }
        ConcreteKind::Gemini => {
            if provider.key().trim().is_empty() {
                return Some(Vec::new());
            }
            gemini_names(http, &provider.key()).await
        }
        ConcreteKind::Script | ConcreteKind::Google => {
            let bin = provider.command.first().map(String::as_str).unwrap_or("");
            if bin.is_empty() {
                None
            } else if command_present(bin) {
                let mut names = provider.models.clone();
                if !provider.chat_model.is_empty() {
                    names.push(provider.chat_model.clone());
                }
                Some(names)
            } else {
                Some(Vec::new())
            }
        }
    }
}

async fn gemini_names(http: &Client, key: &str) -> Option<Vec<String>> {
    let resp = http
        .get("https://generativelanguage.googleapis.com/v1beta/models")
        .header("x-goog-api-key", key)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    let mut names = Vec::new();
    for row in body
        .get("models")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(name) = row.get("name").and_then(|v| v.as_str()) {
            names.push(name.rsplit('/').next().unwrap_or(name).to_string());
        }
    }
    Some(names)
}

fn command_present(bin: &str) -> bool {
    let path = std::path::Path::new(bin);
    if path.is_absolute() {
        return path.is_file();
    }
    if let Ok(dirs) = std::env::var("PATH") {
        for dir in dirs.split(':') {
            if std::path::Path::new(dir).join(bin).is_file() {
                return true;
            }
        }
    }
    false
}

/// A configured name matches a live name, including a missing `:latest` tag.
pub fn name_listed(configured: &str, live: &[String]) -> bool {
    let want = configured.trim();
    if want.is_empty() {
        return false;
    }
    live.iter().any(|name| {
        let name = name.trim();
        name == want
            || name.strip_suffix(":latest") == Some(want)
            || want.strip_suffix(":latest") == Some(name)
            || name.rsplit('/').next() == Some(want)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configured_name_matches_the_live_list() {
        let live = vec!["qwen2.5-coder:3b".into(), "nomic-embed-text:latest".into()];
        assert!(name_listed("qwen2.5-coder:3b", &live));
        assert!(name_listed("nomic-embed-text", &live));
        assert!(!name_listed("missing-model", &live));
    }

    #[test]
    fn catalog_entry_parses_without_a_window() {
        let choice: ModelChoice = serde_json::from_str(
            r#"{"id":"p/m","provider":"p","host":"h","model":"m","label":"m : h","kind":"openai","coding_rank":0}"#,
        )
        .unwrap();
        assert!(choice.context_window.is_none());
        let with = serde_json::to_value(ModelChoice {
            context_window: Some(8192),
            ..choice
        })
        .unwrap();
        assert_eq!(with["context_window"], 8192);
    }

    #[test]
    fn a_full_model_id_wins_over_the_bare_name() {
        let mut map = HashMap::new();
        let mut named = Sampling::default();
        named.think = Some(true);
        let mut exact = Sampling::default();
        exact.think = Some(false);
        exact.temperature = Some(0.1);
        map.insert("mesh-reason".into(), named);
        map.insert("zenbook-ux582l/mesh-reason".into(), exact);
        let hit = sampling_for_model(&map, "zenbook-ux582l/mesh-reason");
        assert_eq!(hit.think, Some(false));
        assert_eq!(hit.temperature, Some(0.1));
        assert_eq!(
            sampling_for_model(&map, "other/mesh-reason").think,
            Some(true)
        );
    }

    #[test]
    fn a_named_model_is_not_swapped_for_a_sibling() {
        let provider = ProviderState {
            id: "creative".into(),
            host: "creative".into(),
            kind: ConcreteKind::OpenAi,
            configured_kind: "openai".into(),
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key_env: String::new(),
            chat_model: String::new(),
            embed_model: String::new(),
            models: vec![
                "deepseek-r1:14b".into(),
                "qwen2.5:14b-instruct-q4_K_M".into(),
            ],
            coding_bias: true,
            timeout: Duration::from_secs(30),
            openapi_url: String::new(),
            discover: true,
            command: Vec::new(),
            user_agent: String::new(),
            api_key: String::new(),
            sampling: Sampling::default(),
            windows: HashMap::new(),
            tool_protocol: "auto".into(),
            tool_probe_ttl_s: 300,
            status_poll_path: String::new(),
            proxied: false,
            node_local: false,
            exported: false,
        };
        assert_eq!(
            candidates(&provider, "deepseek-r1:14b"),
            vec!["deepseek-r1:14b".to_string()]
        );
    }

    #[test]
    fn coding_rank_prefers_coder_models() {
        assert!(coding_rank("qwen2.5-coder:14b") > coding_rank("qwen2.5:14b-instruct"));
        assert!(coding_rank("qwen2.5:14b-instruct") > coding_rank("notes:latest"));
        assert_eq!(
            pick_coding_model(&[
                "notes:latest".into(),
                "qwen2.5-coder:14b".into(),
                "qwen2.5:14b-instruct".into()
            ])
            .as_deref(),
            Some("qwen2.5-coder:14b")
        );
    }

    #[test]
    fn fallback_policy_skips_auth_and_connection_loss() {
        assert!(!should_fallback("status=401 invalid key"));
        assert!(!should_fallback("gemini API key is empty"));
        assert!(!should_fallback(
            "error sending request: connection refused"
        ));
        assert!(should_fallback("status=503 overloaded"));
        assert!(should_fallback("status=404 model not found"));
    }

    #[test]
    fn roles_follow_the_provider() {
        assert_eq!(map_role(ConcreteKind::Gemini, "assistant"), "model");
        assert_eq!(map_role(ConcreteKind::OpenAi, "model"), "assistant");
        assert_eq!(map_role(ConcreteKind::Ollama, "user"), "user");
        assert_eq!(map_role(ConcreteKind::OpenAi, "node-a"), "user");
        assert_eq!(map_role(ConcreteKind::Ollama, "local/coder"), "assistant");
        assert!(is_human_role("node-a"));
        assert!(!is_human_role("local/coder"));
        assert!(!is_human_role("notice"));
    }

    #[tokio::test]
    async fn legacy_gemini_section_is_the_only_provider_when_unset() {
        let dir = std::env::temp_dir().join(format!("xmesh-models-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.yaml");
        std::fs::write(
            &path,
            r#"
node:
  id: hub
  mode: master
  listen_addr: "127.0.0.1:1"
  hmac_secret_path: "/tmp/hmac"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/m.db"
git:
  bare_repos_root: null
gemini:
  chat_model: "gemini-2.5-flash"
  available_models: ["gemini-2.5-flash", "gemini-2.5-pro"]
"#,
        )
        .unwrap();
        let cfg = AppConfig::load(path.to_str().unwrap(), "/no/such/local.yaml").unwrap();
        let hub = ModelHub::from_config(&cfg).unwrap();
        assert_eq!(hub.default_model().await, "gemini/gemini-2.5-flash");
        let choices = hub.model_choices().await;
        assert_eq!(choices.len(), 2);
        assert!(choices.iter().all(|c| c.kind == "gemini"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn write_cfg(body: &str) -> (std::path::PathBuf, AppConfig) {
        let dir = std::env::temp_dir().join(format!(
            "xmesh-models-{}-{}",
            std::process::id(),
            now_token()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.yaml");
        std::fs::write(&path, body).unwrap();
        let cfg = AppConfig::load(path.to_str().unwrap(), "/no/such/local.yaml").unwrap();
        (dir, cfg)
    }

    fn now_token() -> u128 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    }

    #[tokio::test]
    async fn same_model_name_on_two_hosts_stays_two_choices() {
        let (dir, cfg) = write_cfg(
            r#"
node:
  id: hub
  mode: master
  listen_addr: "127.0.0.1:1"
  hmac_secret_path: "/tmp/hmac"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/m.db"
git:
  bare_repos_root: null
models:
  providers:
    - id: gpu-a
      host: gpu-a
      kind: openai
      base_url: "http://127.0.0.1:9/v1"
      chat_model: coder
      models: ["coder"]
      discover: false
    - id: gpu-b
      host: gpu-b
      kind: openai
      base_url: "http://127.0.0.1:9/v1"
      chat_model: coder
      models: ["coder"]
      discover: false
"#,
        );
        let hub = ModelHub::from_config(&cfg).unwrap();
        let choices = hub.model_choices().await;
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].label, "coder : gpu-a");
        assert_eq!(choices[1].label, "coder : gpu-b");
        assert_ne!(choices[0].id, choices[1].id);
        let err = hub
            .generate("coder", "", &[])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("gpu-a") && err.contains("gpu-b"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_node_hermes_id_is_not_served_by_that_nodes_ollama_provider() {
        let (dir, cfg) = write_cfg(
            r#"
node:
  id: hub
  mode: master
  listen_addr: "127.0.0.1:1"
  hmac_secret_path: "/tmp/hmac"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/m.db"
git:
  bare_repos_root: null
models:
  providers:
    - id: creative
      host: creative
      kind: openai
      base_url: "http://127.0.0.1:9/v1"
      chat_model: qwen
      models: ["qwen"]
      discover: false
"#,
        );
        let hub = ModelHub::from_config(&cfg).unwrap();
        hub.set_node("hub").await;
        assert!(hub.can_serve("creative/qwen").await);
        assert!(!hub.can_serve("creative/hermes-agent").await);

        hub.set_node("creative").await;
        hub.add_provider(crate::config::ProviderConfig {
            id: "hermes".into(),
            host: "creative".into(),
            kind: "openai".into(),
            base_url: "http://127.0.0.1:8642/v1".into(),
            chat_model: "hermes-agent".into(),
            models: vec!["hermes-agent".into()],
            discover: false,
            ..crate::config::ProviderConfig::default()
        })
        .await;
        assert!(hub.can_serve("creative/hermes-agent").await);
        assert!(hub.can_serve("hermes/hermes-agent").await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn a_loopback_openai_provider_is_exported_and_ollama_is_not() {
        let (dir, cfg) = write_cfg(
            r#"
node:
  id: zenbook-ux582l
  mode: node
  listen_addr: "127.0.0.1:1"
  hmac_secret_path: "/tmp/hmac"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/m.db"
git:
  bare_repos_root: null
models:
  providers:
    - id: fermion
      host: zenbook-ux582l
      kind: openai
      base_url: "http://127.0.0.1:8000/v1"
      chat_model: neutrino-2
      models: ["neutrino-2"]
      discover: false
    - id: local
      host: zenbook-ux582l
      kind: ollama
      base_url: "http://127.0.0.1:11434"
      chat_model: mesh-coder
      models: ["mesh-coder"]
      discover: false
"#,
        );
        let hub = ModelHub::from_config(&cfg).unwrap();
        hub.set_node("zenbook-ux582l").await;
        let exported = hub.exported_ids().await;
        assert!(exported.iter().any(|id| id == "fermion/neutrino-2"));
        assert!(!exported.iter().any(|id| id == "local/mesh-coder"));
        assert!(hub.can_serve("fermion/neutrino-2").await);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn two_hosts_are_awaited_together() {
        use axum::extract::State;
        use axum::Json;
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let app = axum::Router::new()
            .route(
                "/v1/chat/completions",
                axum::routing::post(|State(gate): State<Arc<tokio::sync::Barrier>>| async move {
                    gate.wait().await;
                    Json(serde_json::json!({
                        "choices": [{ "message": { "content": "pong" } }]
                    }))
                }),
            )
            .with_state(gate);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.ok();
        });
        let body = format!(
            r#"
node:
  id: hub
  mode: master
  listen_addr: "127.0.0.1:1"
  hmac_secret_path: "/tmp/hmac"
storage:
  primary_url: null
  fallback_sqlite: "/tmp/m.db"
git:
  bare_repos_root: null
models:
  providers:
    - id: gpu-a
      host: gpu-a
      kind: openai
      base_url: "http://{addr}/v1"
      chat_model: coder
      models: ["coder"]
      discover: false
      timeout_secs: 2
    - id: gpu-b
      host: gpu-b
      kind: openai
      base_url: "http://{addr}/v1"
      chat_model: coder
      models: ["coder"]
      discover: false
      timeout_secs: 2
"#
        );
        let (dir, cfg) = write_cfg(&body);
        let hub = ModelHub::from_config(&cfg).unwrap();
        let turns = [ChatTurn {
            role: "user".into(),
            text: "ping".into(),
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        }];
        let joined = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(
                hub.generate("gpu-a/coder", "", &turns),
                hub.generate("gpu-b/coder", "", &turns),
            )
        })
        .await
        .expect("hosts were awaited one after another");
        assert_eq!(joined.0.unwrap(), "pong");
        assert_eq!(joined.1.unwrap(), "pong");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
