use crate::config::{AppConfig, NodeMode};
use crate::git_sync::{discover_bare_repos, scan_bare_repo, scan_workdir};
use crate::hub;
use crate::models::{Attachment, ChatTurn, ModelChoice, ModelHub, StreamEvent};
use crate::retrieve::{
    assemble_context, coding_preamble, decayed_utility, map_entries, ENTRY_EXEMPLAR, ENTRY_LEARNED,
};
use crate::storage::pb::cluster_service_client::ClusterServiceClient;
use crate::storage::pb::{ContextEntry, EntryType, NodeTaskRequest, SessionMessage, SyncEnvelope};
use crate::storage::{
    channel_group, cmp_sidebar, now_ms, AuditEvent, ChannelGroup, ChannelPref, ChannelRow,
    SidebarKey, Storage,
};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::{
    extract::{Path as AxumPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::convert::Infallible;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tokio_stream::{wrappers::ReceiverStream, StreamExt};
use tracing::warn;

#[derive(Clone)]
pub struct Presence {
    pub channel: String,
    pub viewing: bool,
}

#[derive(Clone)]
pub struct WebState {
    pub cfg: Arc<AppConfig>,
    pub db: Arc<Storage>,
    pub models: Arc<ModelHub>,
    pub hmac_key: [u8; 32],
    pub node_key: Option<[u8; 32]>,
    pub peer_keys: HashMap<String, [u8; 32]>,
    pub status: Arc<RwLock<IndexStatus>>,
    pub presence: Arc<std::sync::Mutex<Presence>>,
    pub neighbors: Arc<Mutex<Vec<crate::discover::Neighbor>>>,
    /// channel -> (typing|reply, expiry epoch ms)
    pub live: Arc<Mutex<HashMap<String, (String, i64)>>>,
    /// Pending agent replies. Cancel and steer look a reply up here.
    pub flights: Arc<crate::flights::Board>,
    /// Last load report from each daemon, including this one.
    pub loads: Arc<Mutex<HashMap<String, crate::orchestrate::HostLoad>>>,
    /// Agent replies this process is running right now.
    pub local_inflight: Arc<AtomicU32>,
    /// Last streamed token. A live reply that does not move this is stalled.
    pub last_token_ms: Arc<AtomicI64>,
    /// Spans already sent to a model for this channel. A later ```read
    /// that lands inside one is answered without another disk read.
    pub ir_spans: Arc<Mutex<HashMap<String, Vec<crate::ir::CachedSpan>>>>,
    /// Per-chat meters and the partial reply, so the status bar and a chat
    /// switch can show a turn that is still generating.
    pub pulse: Arc<crate::pulse::Board>,
    /// Local multiplexed events for `GET /api/events`.
    pub events: Arc<crate::events::Bus>,
    pub coordinator_epoch: Arc<std::sync::atomic::AtomicU64>,
    /// Mesh coordinator node id. Phase 1 starts as the configured hub.
    pub coordinator_id: Arc<Mutex<String>>,
    pub actor_nonces: Arc<crate::actor::ReplayWindow>,
    /// Last unsigned composer, browse, CLI, or MCP action.
    pub last_operator_activity_ms: Arc<AtomicI64>,
    /// Sleep announce. Heartbeats publish this flag.
    pub suspended: Arc<std::sync::atomic::AtomicBool>,
    /// Wake barrier. Chat and admission stay gated until a wake frame commits.
    pub wake_gated: Arc<std::sync::atomic::AtomicBool>,
    /// Hub registry and idle latch. Nodes keep a stub that always allows loads.
    pub idle: Arc<crate::idle::HubIdle>,
    /// DR-80/82 startup probe. `sandbox = false` drops check, exec, and run_script.
    pub sandbox: crate::exec_sandbox::Capability,
    /// Live DR-84 candidate per `channel\nthread` while a matching roles graph runs.
    pub patch_audit: Arc<Mutex<HashMap<String, crate::patch_audit::Live>>>,
    /// Token ledger and pending hourly rollups.
    pub usage: Arc<crate::usage::Ledger>,
    /// Caller actor for the chat currently running on `channel\nthread`.
    pub usage_actors: Arc<Mutex<HashMap<String, String>>>,
    /// Catalog ids the hub marked as cloud providers.
    pub cloud_models: Arc<Mutex<HashSet<String>>>,
    /// Generation of the chat search currently allowed to publish results.
    pub search_gen: Arc<AtomicU64>,
    /// Set when the UI cancels the running chat search.
    pub search_cancel: Arc<AtomicBool>,
}

#[derive(Clone, Serialize, Default)]
pub struct IndexStatus {
    pub busy: bool,
    pub phase: String,
    pub current_repo: String,
    pub done_repos: usize,
    pub total_repos: usize,
    pub indexed_files: usize,
    pub mode: String,
    pub embeddings: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ChatReq {
    pub channel: String,
    pub thread: String,
    pub prompt: String,
    pub model: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    /// Re-run the model on the thread as stored. Used after an edit.
    #[serde(default)]
    pub rerun: bool,
    #[serde(default)]
    pub debate: bool,
    /// When false, store the message and do not call a model.
    #[serde(default = "default_true")]
    pub agentic: bool,
    /// Replaces the system prompt for this message only.
    #[serde(default)]
    pub prompt_override: String,
    /// When set, overrides `models.sampling.think` for this message.
    #[serde(default)]
    pub think: Option<bool>,
    /// When set, overrides `reasoning_effort` for this message.
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    /// Chat tools checkbox. Defaults to on. Cloud providers ignore this and
    /// follow `sandbox_tools` in config.
    #[serde(default = "default_true")]
    pub tools: bool,
    /// Display name of the node that first sent this task. Empty means this daemon.
    #[serde(default)]
    pub owner: String,
    /// Run the selected models one role-stage at a time. Off keeps the
    /// current debate, where the seats answer together.
    #[serde(default)]
    pub roles_graph: bool,
    /// The pipeline frozen for this debate. Empty uses the thread record.
    #[serde(default)]
    pub pipeline: Option<crate::roles::RoleGraph>,
}

fn default_true() -> bool {
    true
}

fn agentic_key(channel: &str) -> String {
    setting_key("ag", channel)
}

fn suggest_key(channel: &str) -> String {
    setting_key("sg", channel)
}

fn auto_apply_key(channel: &str) -> String {
    setting_key("au", channel)
}

async fn auto_apply_enabled(st: &WebState, channel: &str) -> bool {
    match st
        .db
        .get_setting(&auto_apply_key(channel))
        .await
        .unwrap_or_default()
        .as_str()
    {
        "1" => true,
        "0" => false,
        _ => st.cfg.git.auto_apply,
    }
}

fn debate_key(channel: &str, thread: &str) -> String {
    setting_key("dv", &format!("{channel}\n{thread}"))
}

fn setting_key(prefix: &str, channel: &str) -> String {
    crate::storage::setting_storage_key(prefix, channel)
}

#[derive(Deserialize)]
pub struct ForkThreadReq {
    pub channel: String,
    pub src_thread: String,
    pub dst_thread: String,
    pub keep_head: usize,
    pub keep_tail: usize,
}

#[derive(Deserialize)]
pub struct HistoryQuery {
    pub channel: String,
    pub thread: String,
}
#[derive(Deserialize)]
pub struct ThreadsQuery {
    pub channel: String,
}
#[derive(Deserialize)]
pub struct ReindexQuery {
    pub namespace: String,
}
#[derive(Deserialize)]
pub struct MemListQuery {
    pub channel: String,
}
#[derive(Deserialize)]
pub struct MemDelQuery {
    pub id: String,
}
#[derive(Deserialize)]
pub struct LearnReq {
    pub channel: String,
    pub title: String,
    pub text: String,
    pub pin: bool,
}
#[derive(Deserialize)]
pub struct ApproveReq {
    pub node_grpc_url: String,
    pub target_repo: String,
    pub unified_diff: String,
    pub deploy_pipeline: String,
}
#[derive(Deserialize)]
pub struct ChannelUpsert {
    pub name: String,
    #[serde(default)]
    pub visibility: String,
    #[serde(default)]
    pub namespace: String,
    #[serde(default)]
    pub context_namespaces: Vec<String>,
}

pub fn router(state: Arc<WebState>) -> Router {
    Router::new()
        .route("/", get(|| async { Html(include_str!("../assets/index.html")) }))
        .route("/api/health", get(handle_health))
        .route("/api/chat", post(handle_persistent_chat))
        .route("/api/chat/cancel", post(handle_cancel))
        .route("/api/chat/steer", post(handle_steer))
        .route("/api/chat/feedback", post(handle_feedback))
        .route("/api/preferences", get(handle_preferences))
        .route("/api/preferences/export", post(handle_preferences_export))
        .route(
            "/api/internal/load",
            get(handle_load_get).post(handle_load_post),
        )
        .route("/api/internal/delegate", post(handle_delegate))
        .route("/api/internal/run-graph", post(handle_run_graph))
        .route(
            "/api/internal/coordinator/transit",
            post(handle_coordinator_transit),
        )
        .route(
            "/api/internal/context-snapshot",
            get(handle_context_snapshot),
        )
        .route("/api/actor/invite", post(handle_actor_invite))
        .route("/api/actor/claim", post(handle_actor_claim))
        .route("/api/actor/revoke", post(handle_actor_revoke))
        .route("/api/actor/:actor_id", get(handle_actor_get))
        .route("/api/history", get(handle_history))
        .route("/api/threads", get(handle_list_threads).post(handle_new_thread))
        .route("/api/memory/learn", post(handle_learn))
        .route("/api/memory/promote", post(handle_promote))
        .route("/api/knowledge/search", get(handle_knowledge_search))
        .route(
            "/api/knowledge/proposals",
            get(handle_knowledge_proposals).post(handle_knowledge_propose),
        )
        .route(
            "/api/knowledge/proposals/:proposal_id/approve",
            post(handle_knowledge_approve),
        )
        .route(
            "/api/knowledge/proposals/:proposal_id/reject",
            post(handle_knowledge_reject),
        )
        .route(
            "/api/knowledge/cards/:card_id/vote",
            post(handle_knowledge_vote),
        )
        .route("/api/knowledge/reindex", post(handle_knowledge_reindex))
        .route("/api/internal/suspend", post(handle_suspend))
        .route("/api/internal/peer-release", post(handle_peer_release))
        .route("/api/internal/operator", post(handle_operator_touch))
        .route("/api/task/approve", post(handle_approve))
        .route("/api/internal/reindex", post(handle_reindex))
        .route("/api/internal/ir", post(handle_ir))
        .route("/api/internal/repo-rules", post(handle_repo_rules))
        .route("/api/prompts", get(handle_prompts_get).post(handle_prompts_post))
        .route("/api/internal/journal", post(handle_journal))
        .route("/api/internal/debate", post(handle_debate_checkpoint))
        .route("/api/internal/complete", post(handle_complete))
        .route("/api/internal/backend-status", get(handle_backend_status))
        .route("/api/config", get(handle_config))
        .route("/api/model-status", get(handle_model_status))
        .route("/api/threads/fork", post(handle_fork_thread))
        .route("/api/threads/open", post(handle_open_thread))
        .route("/api/alias", get(handle_alias_get).post(handle_alias_set))
        .route("/api/chat-pref", get(handle_chat_pref_get).post(handle_chat_pref_set))
        .route("/api/pipeline", get(handle_pipeline_get).post(handle_pipeline_post))
        .route("/api/memory", get(handle_list_memory).delete(handle_delete_memory))
        .route("/api/channels", get(handle_list_channels).post(handle_upsert_channel))
        .route("/api/channel-state", post(handle_channel_state))
        .route("/api/presence", post(handle_presence))
        .route("/api/share", post(handle_share))
        .route("/api/permalink", post(handle_permalink))
        .route("/api/messages/debug", get(handle_message_debug))
        .route("/api/messages/edit", post(handle_message_edit))
        .route("/api/messages/delete", post(handle_message_delete))
        .route("/api/channels/clone", post(handle_clone_channel))
        .route("/api/neighbors", get(handle_neighbors))
        .route("/api/typing", post(handle_typing))
        .route("/api/p2p/open", post(handle_p2p_open))
        .route("/api/p2p/hello", post(handle_p2p_hello))
        .route("/api/p2p/push", post(handle_p2p_push))
        .route("/api/p2p/pull", get(handle_p2p_pull))
        .route(
            "/api/mesh/context",
            get(handle_mesh_context).post(handle_mesh_context_put),
        )
        .route("/api/mesh/append", post(handle_mesh_append))
        .route("/api/mesh/edit", post(handle_mesh_edit))
        .route("/api/mesh/delete", post(handle_mesh_delete))
        .route("/api/mesh/typing", post(handle_mesh_typing))
        .route("/api/mesh/live", get(handle_mesh_live))
        .route("/api/internal/web", post(handle_internal_web))
        .route("/api/join", post(handle_join))
        .route("/api/inspect", post(handle_inspect))
        .route("/api/audit", get(handle_audit).post(handle_audit_post))
        .route("/api/mesh/channels", get(handle_mesh_channels))
        .route("/api/mesh/activity", get(handle_mesh_activity))
        .route("/api/mesh/share", post(handle_mesh_share))
        .route("/api/mesh/join", post(handle_mesh_join))
        .route("/api/mesh/history", get(handle_mesh_history))
        .route("/api/agentic", get(handle_agentic_get).post(handle_agentic_set))
        .route(
            "/api/auto-apply",
            get(handle_auto_apply_get).post(handle_auto_apply_set),
        )
        .route(
            "/api/suggest-pref",
            get(handle_suggest_get).post(handle_suggest_set),
        )
        .route("/api/suggest", post(handle_suggest))
        .route("/api/chat-search", post(handle_chat_search))
        .route("/api/chat-search/cancel", post(handle_chat_search_cancel))
        .route("/api/internal/chat-search", post(handle_internal_chat_search))
        .route("/api/mcp", post(handle_mcp))
        .route("/api/analytics", get(handle_analytics))
        .route("/api/branch", get(handle_branch_get).post(handle_branch_set))
        .route("/api/git", post(handle_git))
        .route("/api/thread-read", post(handle_thread_read))
        .route("/api/status", get(|State(st): State<Arc<WebState>>| async move {
            Json(st.status.read().await.clone())
        }))
        .route("/api/usage", get(handle_usage))
        .route(
            "/api/cron/schedules",
            get(handle_cron_list).post(handle_cron_upsert),
        )
        .route("/api/cron/schedules/:id", delete(handle_cron_delete))
        .route("/api/internal/cron/tick", post(handle_cron_tick))
        .route("/api/pulse", get(handle_pulse))
        .route("/api/events", get(handle_events))
        .route("/api/hardware", get(handle_hardware))
        .route("/v1/models", get(handle_oai_models))
        .route("/v1/models/*id", get(handle_oai_model))
        .route("/v1/chat/completions", post(handle_oai_chat))
        .route("/v1/completions", post(handle_oai_completions))
        .route("/v1/embeddings", post(handle_oai_embeddings))
        .route("/v1/responses", post(handle_oai_responses))
        .route("/v1/*rest", axum::routing::any(handle_oai_missing))
        .layer(axum::extract::DefaultBodyLimit::max(25 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            actor_middleware,
        ))
        .with_state(state)
}

pub fn ui_router(state: Arc<WebState>) -> Router {
    let lock_mesh = crate::mesh_tls::load(&state.cfg.node).is_some()
        || state
            .cfg
            .node
            .mesh_tls_addr
            .as_deref()
            .map(str::trim)
            .is_some_and(|addr| !addr.is_empty());
    router(state).layer(axum::middleware::from_fn(move |req, next| {
        let lock_mesh = lock_mesh;
        async move { mesh_loopback_only(lock_mesh, req, next).await }
    }))
}

pub fn mesh_router(state: Arc<WebState>) -> Router {
    router(state)
}

async fn mesh_loopback_only(
    lock_mesh: bool,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if lock_mesh && req.uri().path().starts_with("/api/mesh/") {
        let loopback = req
            .extensions()
            .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
            .map(|info| info.0.ip().is_loopback())
            .unwrap_or(false);
        if !loopback {
            return (
                StatusCode::FORBIDDEN,
                "mesh routes on this port are only reachable from localhost; use mesh_tls_addr or an SSH forward",
            )
                .into_response();
        }
    }
    next.run(req).await
}

fn mode_name(mode: &NodeMode) -> &'static str {
    match mode {
        NodeMode::Master => "master",
        NodeMode::Node => "node",
    }
}

fn master_url(cfg: &AppConfig) -> Option<&str> {
    match cfg.node.mode {
        NodeMode::Node => cfg.node.master_url.as_deref().filter(|s| !s.is_empty()),
        NodeMode::Master => None,
    }
}

fn mesh_base(cfg: &AppConfig) -> Option<&str> {
    cfg.node
        .master_mesh
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| master_http(cfg))
}

fn hub_client(cfg: &AppConfig, timeout_secs: u64) -> reqwest::Client {
    let mut builder =
        reqwest::Client::builder().timeout(std::time::Duration::from_secs(timeout_secs));
    if let Some(mat) = crate::mesh_tls::load(&cfg.node) {
        if let (Ok(id), Ok(ca)) = (
            reqwest::Identity::from_pem(mat.identity_pem().as_bytes()),
            reqwest::Certificate::from_pem(mat.ca_pem.as_bytes()),
        ) {
            builder = builder.identity(id).add_root_certificate(ca);
        }
    }
    builder.build().unwrap_or_else(|_| reqwest::Client::new())
}

fn master_http(cfg: &AppConfig) -> Option<&str> {
    match cfg.node.mode {
        NodeMode::Node => cfg
            .node
            .master_http
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        NodeMode::Master => None,
    }
}

async fn handle_health(State(st): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "mode": mode_name(&st.cfg.node.mode),
        "embeddings": st.models.embeddings_configured().await
    }))
}

async fn handle_config(State(st): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let mut models = st.models.model_choices().await;
    let mut default_model = st.models.default_model().await;
    if let Some(base) = master_http(&st.cfg) {
        if let Some(remote) = fetch_hub_config(base).await {
            if default_model.is_empty() {
                default_model = remote.default_model;
            }
            for choice in remote.models {
                if !models.iter().any(|m| m.id == choice.id) {
                    models.push(choice);
                }
            }
        }
    }
    if master_http(&st.cfg).is_none() {
        append_exported_models(&st, &mut models);
    }
    if master_http(&st.cfg).is_none() {
        for choice in models.iter_mut() {
            if choice.kind == "gemini" || choice.proxied {
                choice.host = st.cfg.node.id.clone();
                choice.label = format!("{} : {}", choice.model, choice.host);
                choice.proxied = true;
            }
        }
    }
    for choice in models.iter_mut() {
        choice.cloud = choice.cloud || catalog_cloud(&st, choice);
    }
    if let Ok(mut guard) = st.cloud_models.lock() {
        guard.clear();
        for choice in &models {
            if choice.cloud {
                guard.insert(choice.id.clone());
            }
        }
    }
    Json(serde_json::json!({
        "default_model": default_model,
        "models": models,
        "mode": mode_name(&st.cfg.node.mode),
        "node_id": st.cfg.node.id,
        "hub_http": master_http(&st.cfg).unwrap_or(""),
        "embeddings": st.models.embeddings_configured().await,
        "debate_max_rounds": st.cfg.models.debate_max_rounds.min(6),
        "debate_rounds_default": st.cfg.models.debate_max_rounds,
        "roles": st.cfg.node.roles,
        "think": st.cfg.models.sampling.think,
        "model_think": st.cfg.models.model_sampling.iter().filter_map(|(k, v)| v.think.map(|on| (k, on))).collect::<HashMap<_, _>>(),
        "reasoning_effort": st.cfg.models.sampling.reasoning_effort.map(|effort| effort.as_str()),
        "model_reasoning_effort": st.cfg.models.model_sampling.iter().filter_map(|(k, v)| v.reasoning_effort.map(|effort| (k, effort.as_str()))).collect::<HashMap<_, _>>(),
        "coordinator_priority": coordinator_priority_of(&st).await,
        "coordinator": resolved_coordinator(&st).await,
        "coordinator_epoch": st.coordinator_epoch.load(Ordering::Relaxed)
    }))
}

fn append_exported_models(st: &WebState, models: &mut Vec<crate::models::ModelChoice>) {
    let now = now_ms();
    let Ok(guard) = st.loads.lock() else {
        return;
    };
    for host in guard.values() {
        if now.saturating_sub(host.updated_ms) >= crate::journal::FRESH_MS {
            continue;
        }
        for id in &host.exported {
            if models.iter().any(|choice| choice.id == *id) {
                continue;
            }
            let model = id.rsplit_once('/').map(|(_, name)| name).unwrap_or(id);
            models.push(crate::models::ModelChoice {
                id: id.clone(),
                provider: host.node.clone(),
                label: format!("{model} : {}", host.node),
                host: host.node.clone(),
                kind: "openai".into(),
                coding_rank: crate::models::coding_rank(model),
                proxied: false,
                context_window: host.exported_windows.get(id).copied().filter(|n| *n > 0),
                cloud: false,
                model: model.to_string(),
            });
        }
    }
}

#[derive(Deserialize)]
struct RemoteCatalog {
    #[serde(default)]
    default_model: String,
    #[serde(default)]
    models: Vec<ModelChoice>,
}

async fn fetch_hub_config(base: &str) -> Option<RemoteCatalog> {
    let url = format!("{}/api/config", base.trim_end_matches('/'));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .ok()?;
    client.get(url).send().await.ok()?.json().await.ok()
}

async fn merge_public_channels(
    st: &WebState,
    mut rows: Vec<ChannelRow>,
    remote: Vec<ChannelRow>,
) -> Vec<ChannelRow> {
    let mut parked = false;
    for ch in &remote {
        if ch.visibility != "public" {
            continue;
        }
        let blocks = rows
            .iter()
            .any(|row| row.name == ch.name && row.visibility == "private");
        if !blocks {
            continue;
        }
        match st.db.park_private_aside(&ch.name).await {
            Ok(true) => parked = true,
            Ok(false) => {}
            Err(err) => warn!("channel {}: {err}", ch.name),
        }
    }
    if parked {
        rows = st.db.list_channel_rows().await.unwrap_or(rows);
    }
    for ch in remote {
        if rows.iter().any(|row| row.name == ch.name) {
            continue;
        }
        if st.db.upsert_channel(&ch).await.is_err() {
            continue;
        }
        rows.push(ch);
    }
    rows
}

async fn handle_list_channels(
    State(st): State<Arc<WebState>>,
) -> Result<Json<Vec<SidebarChannel>>, StatusCode> {
    let mut rows = st
        .db
        .list_channel_rows()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut remote_seq = std::collections::HashMap::new();
    if mesh_base(&st.cfg).is_some() {
        if let Some(mesh) = fetch_mesh(&st.cfg, &st.cfg.node.id).await {
            remote_seq = mesh.activity;
            rows = merge_public_channels(&st, rows, mesh.channels).await;
        }
    } else if let Some(url) = master_url(&st.cfg) {
        if let Ok(remote) = hub::list_public(url).await {
            let remote = remote
                .into_iter()
                .map(|ch| ChannelRow::from_proto(&ch))
                .collect();
            rows = merge_public_channels(&st, rows, remote).await;
        }
    }
    if matches!(st.cfg.node.mode, NodeMode::Master) {
        if let Ok(local_seq) = st.db.activity().await {
            for (name, seq) in local_seq {
                remote_seq.insert(name, seq);
            }
        }
    }
    if !rows.iter().any(|r| r.name == "general") {
        rows.insert(
            0,
            ChannelRow {
                name: "general".into(),
                visibility: "public".into(),
                namespace: "general".into(),
                origin_node: st.cfg.node.id.clone(),
                context_namespaces: vec!["general".into()],
                updated_at_ms: 0,
            },
        );
    }
    let remote_live = if let Some(base) = mesh_base(&st.cfg) {
        fetch_remote_live(&st.cfg, base).await.unwrap_or_default()
    } else {
        HashMap::new()
    };
    let mut sidebar = Vec::with_capacity(rows.len());
    for row in rows {
        let pref = st
            .db
            .get_pref(&row.name)
            .await
            .unwrap_or_else(|_| ChannelPref::bare(&row.name));
        let local_max = st.db.max_seq(&row.name).await.unwrap_or(0);
        let max_seq = local_max.max(*remote_seq.get(&row.name).unwrap_or(&0));
        let unread = (max_seq - pref.last_read_seq).max(0);
        let members = st.db.list_members(&row.name).await.unwrap_or_default();
        let local_live = st
            .live
            .lock()
            .ok()
            .and_then(|map| {
                map.get(&row.name)
                    .and_then(|(kind, until)| (*until > now_ms()).then(|| kind.clone()))
            })
            .unwrap_or_default();
        let live = if local_live.is_empty() {
            remote_live.get(&row.name).cloned().unwrap_or_default()
        } else {
            local_live
        };
        let p2p = st.db.get_p2p(&row.name).await.ok().flatten().is_some();
        sidebar.push(SidebarChannel {
            group: channel_group(&row.name, &row.visibility),
            pinned: pref.pinned,
            muted: pref.muted,
            archived: pref.archived && row.name != "general",
            closed: pref.closed && row.name != "general",
            read_count: pref.last_read_seq.max(0),
            unread_count: unread,
            use_count: pref.use_count,
            members,
            live,
            p2p,
            name: row.name,
            visibility: row.visibility,
            namespace: row.namespace,
            origin_node: row.origin_node,
        });
    }
    sidebar.sort_by(|a, b| {
        cmp_sidebar(
            &SidebarKey {
                group: a.group,
                pinned: a.pinned,
                use_count: a.use_count,
                name: a.name.clone(),
            },
            &SidebarKey {
                group: b.group,
                pinned: b.pinned,
                use_count: b.use_count,
                name: b.name.clone(),
            },
        )
    });
    Ok(Json(sidebar))
}

#[derive(Clone, Serialize)]
struct SidebarChannel {
    name: String,
    visibility: String,
    namespace: String,
    origin_node: String,
    group: ChannelGroup,
    pinned: bool,
    muted: bool,
    archived: bool,
    closed: bool,
    read_count: i64,
    unread_count: i64,
    use_count: i64,
    members: Vec<String>,
    #[serde(default)]
    live: String,
    #[serde(default)]
    p2p: bool,
}

#[derive(Deserialize)]
struct MeshView {
    #[serde(default)]
    channels: Vec<ChannelRow>,
    #[serde(default)]
    activity: std::collections::HashMap<String, i64>,
}

async fn fetch_mesh(cfg: &AppConfig, node_id: &str) -> Option<MeshView> {
    let base = mesh_base(cfg)?;
    let client = hub_client(cfg, 8);
    let root = base.trim_end_matches('/');
    let channels: Vec<ChannelRow> = client
        .get(format!("{root}/api/mesh/channels"))
        .query(&[("node_id", node_id)])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let activity: std::collections::HashMap<String, i64> = client
        .get(format!("{root}/api/mesh/activity"))
        .query(&[("node_id", node_id)])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    Some(MeshView { channels, activity })
}

async fn handle_upsert_channel(
    State(st): State<Arc<WebState>>,
    Json(req): Json<ChannelUpsert>,
) -> Result<Json<ChannelRow>, StatusCode> {
    let namespace = if req.namespace.trim().is_empty() {
        req.name.clone()
    } else {
        req.namespace
    };
    let mut contexts = req.context_namespaces;
    if contexts.is_empty() {
        contexts.push(namespace.clone());
    }
    let row = ChannelRow {
        name: req.name,
        visibility: if req.visibility.trim().is_empty() {
            "private".into()
        } else {
            req.visibility
        },
        namespace,
        origin_node: st.cfg.node.id.clone(),
        context_namespaces: contexts,
        updated_at_ms: now_ms(),
    };
    st.db
        .upsert_channel(&row)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let stored = st
        .db
        .get_channel(&row.name)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .unwrap_or(row);
    if stored.visibility == "public" {
        if let Some(url) = master_url(&st.cfg) {
            let env = SyncEnvelope {
                schema_version: 2,
                source_node: st.cfg.node.id.clone(),
                timestamp_ms: now_ms(),
                channels: vec![stored.to_proto()],
                ..Default::default()
            };
            if let Err(err) =
                hub::push_envelope(url, env, &st.cfg.node.id, st.node_key.as_ref()).await
            {
                warn!("public channel was saved locally but not published: {err}");
            }
        }
    }
    Ok(Json(stored))
}

fn context_messages(rows: Vec<SessionMessage>) -> Vec<SessionMessage> {
    rows.into_iter()
        .filter(|row| row.author != "notice")
        .collect()
}

async fn channel_visibility(st: &WebState, name: &str) -> String {
    match st.db.get_channel(name).await.ok().flatten() {
        Some(ch) => ch.visibility,
        None if name == "general" => "public".into(),
        None => "private".into(),
    }
}

async fn channel_is_public(st: &WebState, name: &str) -> bool {
    channel_visibility(st, name).await == "public"
}

async fn handle_history(
    State(st): State<Arc<WebState>>,
    Query(q): Query<HistoryQuery>,
) -> Result<Json<Vec<HistoryItem>>, StatusCode> {
    if channel_is_public(&st, &q.channel).await
        && st
            .db
            .thread_visibility(&q.channel, &q.thread)
            .await
            .unwrap_or_default()
            != "private"
    {
        if let Some(url) = master_url(&st.cfg) {
            if let Ok(env) = hub::query_namespace(url, &q.channel).await {
                for msg in env.messages.into_iter().filter(|m| m.thread_id == q.thread) {
                    let _ = st.db.append_message(&msg).await;
                }
            }
        }
        sync_public_history_meta(&st, &q.channel, &q.thread).await;
    }
    if channel_visibility(&st, &q.channel).await == "shared" {
        if let Some(base) = mesh_base(&st.cfg) {
            if let Some(msgs) =
                fetch_shared_history(&st.cfg, base, &st.cfg.node.id, &q.channel, &q.thread).await
            {
                for msg in msgs {
                    apply_synced(&st, &q.channel, msg).await;
                }
            }
        }
    }
    if let Some(link) = st.db.get_p2p(&q.channel).await.ok().flatten() {
        if let Some(msgs) = pull_p2p(&link, &q.thread).await {
            for msg in msgs {
                apply_synced(&st, &q.channel, msg).await;
            }
        }
    }
    let msgs = st
        .db
        .load_shown(&q.channel, &q.thread, 200)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let threads = st.db.list_threads(&q.channel).await.unwrap_or_default();
    let mut counts = HashMap::new();
    if q.thread == "main" {
        for m in &msgs {
            let child = format!("m{}", m.message.seq);
            if threads.iter().any(|t| t == &child) {
                if let Ok(pair) = st.db.thread_progress(&q.channel, &child).await {
                    counts.insert(child, pair);
                }
            }
        }
    }
    Ok(Json(
        msgs.into_iter()
            .map(|m| {
                let child = format!("m{}", m.message.seq);
                let linked = q.thread == "main" && counts.contains_key(&child);
                let (total, unread) = counts.get(&child).copied().unwrap_or((0, 0));
                HistoryItem {
                    role: m.message.author,
                    text: m.message.content,
                    created_at_ms: m.message.created_at_ms,
                    seq: m.message.seq,
                    edited_at_ms: m.edited_at_ms,
                    started_at_ms: m.started_at_ms,
                    finished_at_ms: m.finished_at_ms,
                    reply_thread: if linked { child } else { String::new() },
                    thread_total: if linked { total.max(0) as u64 } else { 0 },
                    thread_unread: if linked { unread.max(0) as u64 } else { 0 },
                    vote: m.vote,
                    thought: m.thought,
                    detail: m.detail,
                }
            })
            .collect(),
    ))
}

#[derive(Serialize)]
struct HistoryItem {
    role: String,
    text: String,
    created_at_ms: i64,
    seq: u64,
    #[serde(default)]
    edited_at_ms: i64,
    #[serde(default)]
    started_at_ms: i64,
    #[serde(default)]
    finished_at_ms: i64,
    #[serde(default)]
    reply_thread: String,
    #[serde(default)]
    thread_total: u64,
    #[serde(default)]
    thread_unread: u64,
    #[serde(default)]
    vote: i32,
    #[serde(default)]
    thought: String,
    #[serde(default)]
    detail: String,
}

#[derive(Deserialize)]
struct HistoryMeta {
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    thought: String,
    #[serde(default)]
    started_at_ms: i64,
    #[serde(default)]
    finished_at_ms: i64,
    #[serde(default)]
    detail: String,
}

async fn sync_public_history_meta(st: &WebState, channel: &str, thread: &str) {
    let coordinator = resolved_coordinator(st).await;
    let Some(base) = coordinator_http(st, &coordinator).await else {
        return;
    };
    let client = hub_client(&st.cfg, 8);
    let url = format!(
        "{}/api/history?channel={}&thread={}",
        base.trim_end_matches('/'),
        urlencoding_lite(channel),
        urlencoding_lite(thread)
    );
    let Ok(resp) = client.get(url).send().await else {
        return;
    };
    let Ok(rows) = resp.json::<Vec<HistoryMeta>>().await else {
        return;
    };
    for row in rows {
        if row.seq == 0 {
            continue;
        }
        let mut patch = serde_json::Map::new();
        if let Ok(serde_json::Value::Object(detail)) =
            serde_json::from_str::<serde_json::Value>(&row.detail)
        {
            patch = detail;
        }
        if !row.thought.trim().is_empty() {
            patch.insert("thought".into(), serde_json::Value::String(row.thought));
        }
        if row.started_at_ms > 0 {
            patch.insert("started_at_ms".into(), serde_json::json!(row.started_at_ms));
        }
        if row.finished_at_ms > 0 {
            patch.insert(
                "finished_at_ms".into(),
                serde_json::json!(row.finished_at_ms),
            );
        }
        if patch.is_empty() {
            continue;
        }
        let _ = st
            .db
            .merge_message_detail(channel, thread, row.seq, serde_json::Value::Object(patch))
            .await;
    }
}

async fn handle_list_threads(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ThreadsQuery>,
) -> Result<Json<Vec<String>>, StatusCode> {
    st.db
        .list_threads(&q.channel)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

#[derive(Deserialize)]
struct NewThreadBody {
    channel: String,
}

async fn handle_new_thread(
    State(st): State<Arc<WebState>>,
    Json(body): Json<NewThreadBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let channel = body.channel.trim();
    if channel.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let existing = st
        .db
        .list_threads(channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut name = String::new();
    for n in 1..500 {
        let candidate = format!("m{n}");
        if !existing.iter().any(|have| have == &candidate) {
            name = candidate;
            break;
        }
    }
    if name.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    st.db
        .set_thread_visibility(channel, &name, "inherit")
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "thread": name })))
}

async fn handle_learn(
    State(st): State<Arc<WebState>>,
    Json(req): Json<LearnReq>,
) -> Result<StatusCode, StatusCode> {
    let summary = if req.pin {
        req.text
    } else {
        st.models
            .distill(&req.text)
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
    };
    let emb = st.models.embed_text(&summary).await.unwrap_or_default();
    let id = blake3::hash(format!("mem:{}:{}", req.channel, req.title).as_bytes())
        .to_hex()
        .to_string();
    let hash = blake3::hash(summary.as_bytes()).to_hex().to_string();
    let entry = ContextEntry {
        id,
        namespace: req.channel.clone(),
        entry_type: if req.pin {
            EntryType::Pinned as i32
        } else {
            EntryType::Learned as i32
        },
        source_path: format!("memory/{}", req.title),
        content: summary,
        content_hash: hash,
        embedding: emb,
        origin_node: st.cfg.node.id.clone(),
        updated_at_ms: now_ms(),
        ..Default::default()
    };
    st.db
        .upsert_proto(&entry, true)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if channel_is_public(&st, &req.channel).await {
        if let Some(url) = master_url(&st.cfg) {
            let env = SyncEnvelope {
                schema_version: 2,
                source_node: st.cfg.node.id.clone(),
                timestamp_ms: now_ms(),
                entries: vec![entry],
                ..Default::default()
            };
            let _ = hub::push_envelope(url, env, &st.cfg.node.id, st.node_key.as_ref()).await;
        }
    }
    Ok(StatusCode::OK)
}

#[derive(Deserialize, Default)]
struct KnowledgeQuery {
    #[serde(default)]
    q: String,
    #[serde(default)]
    tag: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    channel_id: String,
    #[serde(default)]
    status: String,
}

#[derive(Deserialize)]
struct KnowledgeVoteReq {
    vote: i32,
}

#[derive(Deserialize)]
struct KnowledgeProposeReq {
    rel_path: String,
    title: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    avoid: bool,
    body_markdown: String,
    source_channel: String,
    #[serde(default)]
    source_seat: Option<String>,
}

async fn knowledge_channel_vis(st: &WebState, channel: &str) -> String {
    let raw = channel_visibility(st, channel).await;
    crate::storage::normalize_visibility(&raw)
        .unwrap_or("private")
        .to_string()
}

async fn resolve_knowledge_scope(
    st: &WebState,
    scope: &str,
    channel_id: &str,
) -> Result<String, StatusCode> {
    let vis = if channel_id.trim().is_empty() {
        String::new()
    } else {
        knowledge_channel_vis(st, channel_id).await
    };
    let resolved =
        crate::knowledge::default_scope(on_coordinator(st).await, scope, channel_id, &vis);
    if !channel_id.trim().is_empty()
        && knowledge_channel_vis(st, channel_id).await == "shared"
        && resolved == "shared"
    {
        let member = st
            .db
            .member_state(channel_id, &st.cfg.node.id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if member.is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(resolved)
}

async fn knowledge_maybe_proxy(
    st: &WebState,
    headers: &HeaderMap,
    method: reqwest::Method,
    path: &str,
    scope: &str,
    body: Option<Vec<u8>>,
) -> Result<Option<Response>, StatusCode> {
    if scope == "shared" && !on_coordinator(st).await {
        return Ok(Some(
            proxy_coordinator(st, headers, method, path, body).await?,
        ));
    }
    Ok(None)
}

fn knowledge_inactive() -> StatusCode {
    StatusCode::NOT_FOUND
}

async fn handle_knowledge_search(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let path = format!(
        "/api/knowledge/search?q={}&tag={}&scope={}&channel_id={}",
        urlencoding_lite(&query.q),
        urlencoding_lite(&query.tag),
        scope,
        urlencoding_lite(&query.channel_id)
    );
    if let Some(resp) =
        knowledge_maybe_proxy(&st, &headers, reqwest::Method::GET, &path, &scope, None).await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    let tag = if query.tag.trim().is_empty() {
        None
    } else {
        Some(query.tag.as_str())
    };
    let text = crate::knowledge::search_text(&st.db, &st.cfg, &query.q, tag, 8)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "text": text, "scope": scope })).into_response())
}

async fn handle_knowledge_proposals(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let status = if query.status.trim().is_empty() {
        "pending"
    } else {
        query.status.trim()
    };
    let path = format!(
        "/api/knowledge/proposals?status={}&scope={}&channel_id={}",
        urlencoding_lite(status),
        scope,
        urlencoding_lite(&query.channel_id)
    );
    if let Some(resp) =
        knowledge_maybe_proxy(&st, &headers, reqwest::Method::GET, &path, &scope, None).await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    let rows = st
        .db
        .list_knowledge_proposals(status)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "proposals": rows, "scope": scope })).into_response())
}

async fn proposal_channel_allowed(st: &WebState, channel: &str) -> Result<(), StatusCode> {
    if channel.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if crate::quarantine::skips_repo_context(channel) {
        return Err(StatusCode::FORBIDDEN);
    }
    if knowledge_channel_vis(st, channel).await == "private" {
        return Err(StatusCode::FORBIDDEN);
    }
    if knowledge_channel_vis(st, channel).await == "shared" {
        let member = st
            .db
            .member_state(channel, &st.cfg.node.id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if member.is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

async fn handle_knowledge_propose(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<KnowledgeQuery>,
    body: axum::body::Bytes,
) -> Result<Response, StatusCode> {
    let req: KnowledgeProposeReq =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let channel = if query.channel_id.trim().is_empty() {
        req.source_channel.clone()
    } else {
        query.channel_id.clone()
    };
    let scope = resolve_knowledge_scope(&st, &query.scope, &channel).await?;
    let path = format!(
        "/api/knowledge/proposals?scope={}&channel_id={}",
        scope,
        urlencoding_lite(&channel)
    );
    if let Some(resp) = knowledge_maybe_proxy(
        &st,
        &headers,
        reqwest::Method::POST,
        &path,
        &scope,
        Some(body.to_vec()),
    )
    .await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    proposal_channel_allowed(&st, &req.source_channel).await?;
    let actor = caller_actor_id(&st, &headers, &body)?;
    let row = crate::storage::KnowledgeProposal {
        proposal_id: crate::knowledge::sha256_hex(&format!(
            "{}:{}:{}",
            actor,
            req.title,
            crate::knowledge::now_utc()
        ))
        .chars()
        .take(32)
        .collect(),
        rel_path: req.rel_path,
        title: req.title,
        tags_json: serde_json::to_string(&req.tags).unwrap_or_else(|_| "[]".into()),
        is_avoid: if req.avoid { 1 } else { 0 },
        body_markdown: req.body_markdown,
        source_node_id: st.cfg.node.id.clone(),
        source_actor_id: actor,
        source_seat: req.source_seat.filter(|s| !s.trim().is_empty()),
        source_channel: req.source_channel,
        status: "pending".into(),
        reviewed_by: None,
        created_at_utc: crate::knowledge::now_utc(),
        reviewed_at_utc: None,
    };
    if crate::knowledge::confined_path(
        std::path::Path::new(st.cfg.knowledge.repo_dir.trim()),
        &row.rel_path,
    )
    .is_err()
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    st.db
        .insert_knowledge_proposal(&row)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(
        Json(serde_json::json!({ "proposal_id": row.proposal_id, "status": "pending" }))
            .into_response(),
    )
}

async fn handle_knowledge_approve(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    AxumPath(proposal_id): AxumPath<String>,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let path = format!(
        "/api/knowledge/proposals/{proposal_id}/approve?scope={}&channel_id={}",
        scope,
        urlencoding_lite(&query.channel_id)
    );
    if let Some(resp) =
        knowledge_maybe_proxy(&st, &headers, reqwest::Method::POST, &path, &scope, None).await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    let Some(row) = st
        .db
        .knowledge_proposal(&proposal_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    if row.status != "pending" {
        return Err(StatusCode::CONFLICT);
    }
    let repo = std::path::PathBuf::from(st.cfg.knowledge.repo_dir.trim());
    let tags: Vec<String> = serde_json::from_str(&row.tags_json).unwrap_or_default();
    let card = crate::knowledge::render_proposal_card(
        &row.title,
        &tags,
        row.is_avoid != 0,
        &row.body_markdown,
    );
    crate::knowledge::append_card(&repo, &row.rel_path, &card)
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if st.cfg.knowledge.auto_commit_approved && crate::knowledge::git_available(&repo) {
        crate::knowledge::commit_card(&repo, &row.rel_path)
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if st.cfg.knowledge.effective_sync_mode() == "pull_rebase_push" {
            let _ = crate::knowledge::sync_repo(&st.cfg.knowledge);
        }
    }
    crate::knowledge::reindex(&st.db, &st.cfg)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let actor = caller_actor_id(&st, &headers, &[])?;
    st.db
        .set_knowledge_proposal_status(
            &proposal_id,
            "approved",
            &actor,
            crate::knowledge::now_utc(),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "ok": true, "status": "approved" })).into_response())
}

async fn handle_knowledge_reject(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    AxumPath(proposal_id): AxumPath<String>,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let path = format!(
        "/api/knowledge/proposals/{proposal_id}/reject?scope={}&channel_id={}",
        scope,
        urlencoding_lite(&query.channel_id)
    );
    if let Some(resp) =
        knowledge_maybe_proxy(&st, &headers, reqwest::Method::POST, &path, &scope, None).await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    let actor = caller_actor_id(&st, &headers, &[])?;
    st.db
        .set_knowledge_proposal_status(
            &proposal_id,
            "rejected",
            &actor,
            crate::knowledge::now_utc(),
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "ok": true, "status": "rejected" })).into_response())
}

async fn handle_knowledge_vote(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    AxumPath(card_id): AxumPath<String>,
    Query(query): Query<KnowledgeQuery>,
    Json(body): Json<KnowledgeVoteReq>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let path = format!(
        "/api/knowledge/cards/{card_id}/vote?scope={}&channel_id={}",
        scope,
        urlencoding_lite(&query.channel_id)
    );
    let payload = serde_json::to_vec(&serde_json::json!({ "vote": body.vote }))
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(resp) = knowledge_maybe_proxy(
        &st,
        &headers,
        reqwest::Method::POST,
        &path,
        &scope,
        Some(payload),
    )
    .await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    crate::knowledge::vote_card(&st.db, &card_id, body.vote)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(Json(serde_json::json!({ "ok": true })).into_response())
}

async fn handle_knowledge_reindex(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<KnowledgeQuery>,
) -> Result<Response, StatusCode> {
    let scope = resolve_knowledge_scope(&st, &query.scope, &query.channel_id).await?;
    let path = format!(
        "/api/knowledge/reindex?scope={}&channel_id={}",
        scope,
        urlencoding_lite(&query.channel_id)
    );
    if let Some(resp) =
        knowledge_maybe_proxy(&st, &headers, reqwest::Method::POST, &path, &scope, None).await?
    {
        return Ok(resp);
    }
    if !crate::knowledge::active(&st.cfg) {
        return Err(knowledge_inactive());
    }
    if crate::knowledge::git_available(std::path::Path::new(st.cfg.knowledge.repo_dir.trim()))
        && st.cfg.knowledge.effective_sync_mode() == "pull_only"
    {
        let _ = crate::knowledge::sync_repo(&st.cfg.knowledge);
    }
    let count = crate::knowledge::reindex(&st.db, &st.cfg)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "ok": true, "cards": count })).into_response())
}

async fn knowledge_uses_coordinator(st: &WebState, channel: &str) -> bool {
    if on_coordinator(st).await || channel.trim().is_empty() {
        return false;
    }
    let vis = knowledge_channel_vis(st, channel).await;
    vis == "public" || vis == "shared"
}

async fn proxy_knowledge_body(
    st: &WebState,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> String {
    let headers = HeaderMap::new();
    match proxy_coordinator(st, &headers, method, path, body).await {
        Ok(resp) => {
            let status = resp.status();
            match axum::body::to_bytes(resp.into_body(), 1_000_000).await {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if !status.is_success() {
                        return format!("knowledge coordinator status {status}: {text}");
                    }
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) {
                        if let Some(found) = value.get("text").and_then(|v| v.as_str()) {
                            return found.to_string();
                        }
                        if let Some(id) = value.get("proposal_id").and_then(|v| v.as_str()) {
                            return format!("proposal {id} is pending");
                        }
                    }
                    text
                }
                Err(err) => format!("knowledge coordinator body failed: {err}"),
            }
        }
        Err(status) => format!("knowledge coordinator proxy failed: {status}"),
    }
}

async fn run_knowledge_tool(
    st: &WebState,
    channel: &str,
    lookup: &crate::browse::Lookup,
    session: &crate::tools::SessionTools,
    seat: &str,
) -> String {
    if !session.enabled.iter().any(|name| name == &lookup.kind) {
        return crate::tools::unavailable_body(
            &lookup.kind,
            "not enabled for this seat, provider, or node",
            session,
        );
    }
    if !channel.trim().is_empty() && knowledge_channel_vis(st, channel).await == "shared" {
        match st.db.member_state(channel, &st.cfg.node.id).await {
            Ok(None) => return "knowledge is forbidden on this shared channel".into(),
            Err(err) => return format!("knowledge membership failed: {err}"),
            Ok(Some(_)) => {}
        }
    }
    if lookup.kind == "knowledge_search" {
        let (query, tag, limit) = parse_knowledge_search(&lookup.query);
        if knowledge_uses_coordinator(st, channel).await {
            let path = format!(
                "/api/knowledge/search?q={}&tag={}&scope=shared&channel_id={}",
                urlencoding_lite(&query),
                urlencoding_lite(tag.as_deref().unwrap_or("")),
                urlencoding_lite(channel)
            );
            return proxy_knowledge_body(st, reqwest::Method::GET, &path, None).await;
        }
        if !crate::knowledge::active(&st.cfg) {
            return "knowledge is inactive".into();
        }
        return crate::knowledge::search_text(&st.db, &st.cfg, &query, tag.as_deref(), limit)
            .await
            .unwrap_or_else(|err| format!("knowledge search failed: {err}"));
    }
    if crate::quarantine::skips_repo_context(channel)
        || knowledge_channel_vis(st, channel).await == "private"
    {
        return "propose_knowledge is denied on this channel".into();
    }
    let parsed: serde_json::Value = match serde_json::from_str(&lookup.query) {
        Ok(value) => value,
        Err(_) => return "propose_knowledge needs JSON arguments".into(),
    };
    let rel_path = parsed
        .get("rel_path")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let title = parsed.get("title").and_then(|v| v.as_str()).unwrap_or("");
    let body = parsed
        .get("body_markdown")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if rel_path.is_empty() || title.is_empty() || body.is_empty() {
        return "propose_knowledge needs rel_path, title, and body_markdown".into();
    }
    if knowledge_uses_coordinator(st, channel).await {
        let payload = serde_json::json!({
            "rel_path": rel_path,
            "title": title,
            "tags": parsed.get("tags").cloned().unwrap_or(serde_json::json!([])),
            "avoid": parsed.get("avoid").and_then(|v| v.as_bool()).unwrap_or(false),
            "body_markdown": body,
            "source_channel": channel,
            "source_seat": seat,
        });
        let path = format!(
            "/api/knowledge/proposals?scope=shared&channel_id={}",
            urlencoding_lite(channel)
        );
        return proxy_knowledge_body(
            st,
            reqwest::Method::POST,
            &path,
            Some(payload.to_string().into_bytes()),
        )
        .await;
    }
    if !crate::knowledge::active(&st.cfg) {
        return "knowledge is inactive".into();
    }
    if crate::knowledge::confined_path(
        std::path::Path::new(st.cfg.knowledge.repo_dir.trim()),
        rel_path,
    )
    .is_err()
    {
        return "rel_path must stay inside repo_dir".into();
    }
    let tags = parsed
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let avoid = parsed
        .get("avoid")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let row = crate::storage::KnowledgeProposal {
        proposal_id: crate::knowledge::sha256_hex(&format!(
            "{}:{}:{}",
            st.cfg.node.id,
            title,
            crate::knowledge::now_utc()
        ))
        .chars()
        .take(32)
        .collect(),
        rel_path: rel_path.to_string(),
        title: title.to_string(),
        tags_json: serde_json::to_string(&tags).unwrap_or_else(|_| "[]".into()),
        is_avoid: if avoid { 1 } else { 0 },
        body_markdown: body.to_string(),
        source_node_id: st.cfg.node.id.clone(),
        source_actor_id: st.cfg.node.id.clone(),
        source_seat: {
            let seat = seat.trim();
            if seat.is_empty() {
                None
            } else {
                Some(seat.to_string())
            }
        },
        source_channel: channel.to_string(),
        status: "pending".into(),
        reviewed_by: None,
        created_at_utc: crate::knowledge::now_utc(),
        reviewed_at_utc: None,
    };
    match st.db.insert_knowledge_proposal(&row).await {
        Ok(()) => format!("proposal {} is pending", row.proposal_id),
        Err(err) => format!("proposal failed: {err}"),
    }
}

fn parse_knowledge_search(raw: &str) -> (String, Option<String>, usize) {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        let query = value
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let tag = value
            .get("tag")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .filter(|s| !s.trim().is_empty());
        let limit = value.get("limit").and_then(|v| v.as_u64()).unwrap_or(8) as usize;
        return (query, tag, limit);
    }
    (raw.trim().to_string(), None, 8)
}

#[derive(Deserialize)]
struct PromoteReq {
    id: String,
}

async fn handle_promote(
    State(st): State<Arc<WebState>>,
    Json(req): Json<PromoteReq>,
) -> Result<StatusCode, StatusCode> {
    touch_operator(&st);
    let Some((channel, content, tier)) = st
        .db
        .entry_content(&req.id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    if crate::quarantine::promote_allowed(tier, &content).is_err() {
        return Err(StatusCode::CONFLICT);
    }
    st.db
        .set_trust_tier(&req.id, Some(2))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let _ = channel;
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct SuspendReq {
    sleeping: bool,
}

async fn handle_suspend(
    State(st): State<Arc<WebState>>,
    Json(req): Json<SuspendReq>,
) -> StatusCode {
    if req.sleeping {
        let start = now_ms();
        while st.local_inflight.load(Ordering::Relaxed) > 0
            && now_ms().saturating_sub(start) < 30_000
        {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        st.suspended.store(true, Ordering::Relaxed);
        publish_load(&st).await;
        StatusCode::OK
    } else {
        st.suspended.store(false, Ordering::Relaxed);
        st.wake_gated.store(true, Ordering::Relaxed);
        publish_load(&st).await;
        if st.wake_gated.load(Ordering::Relaxed) {
            StatusCode::SERVICE_UNAVAILABLE
        } else {
            StatusCode::OK
        }
    }
}

#[derive(Deserialize)]
struct PeerReleaseReq {
    node: String,
}

async fn handle_peer_release(
    State(st): State<Arc<WebState>>,
    Json(req): Json<PeerReleaseReq>,
) -> StatusCode {
    if req.node.trim().is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    if let Ok(mut closed) = st.idle.fail_closed.lock() {
        closed.remove(&req.node);
    }
    let _ = crate::idle::remove_marker(&st.idle.state_dir, &req.node);
    let _ = st.db.delete_peer_registry(&req.node).await;
    if let Ok(mut guard) = st.loads.lock() {
        guard.remove(&req.node);
    }
    StatusCode::OK
}

async fn handle_operator_touch(State(st): State<Arc<WebState>>) -> StatusCode {
    touch_operator(&st);
    StatusCode::OK
}

async fn handle_approve(
    State(st): State<Arc<WebState>>,
    Json(req): Json<ApproveReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let pipeline_name = req.deploy_pipeline.clone();
    let repo_name = req.target_repo.clone();
    let task_id =
        crate::text::until(&blake3::hash(req.unified_diff.as_bytes()).to_hex(), 16).to_string();
    let exp = now_ms() + 30_000;
    let payload = format!(
        "{}:{}:{}:{}:{}",
        task_id, req.target_repo, req.unified_diff, req.deploy_pipeline, exp
    );
    let sig = blake3::keyed_hash(&st.hmac_key, payload.as_bytes())
        .as_bytes()
        .to_vec();
    let diff_snip: String = req.unified_diff.chars().take(2000).collect();
    let approved_diff = req.unified_diff.clone();
    let mut client = ClusterServiceClient::connect(req.node_grpc_url)
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let res = client
        .execute_task(NodeTaskRequest {
            task_id,
            target_repo: req.target_repo,
            unified_diff: req.unified_diff,
            deploy_pipeline: req.deploy_pipeline,
            master_hmac_sig: sig,
            expires_at_ms: exp,
        })
        .await
        .map_err(|_| StatusCode::FORBIDDEN)?
        .into_inner();
    let mut action =
        if pipeline_name.contains("--force") || pipeline_name.contains("force-with-lease") {
            "git.force_push"
        } else if pipeline_name.contains("push") {
            "git.push"
        } else {
            "task.execute"
        };
    let mut detail = serde_json::json!({"pipeline": pipeline_name, "exit": res.exit_code});
    if let Some(line) = res
        .stdout_log
        .lines()
        .find(|line| line.starts_with("XMESH_GIT "))
    {
        if let Ok(git) =
            serde_json::from_str::<serde_json::Value>(line.trim_start_matches("XMESH_GIT "))
        {
            action = if git.get("force").and_then(|v| v.as_bool()).unwrap_or(false) {
                "git.force_push"
            } else {
                "git.push"
            };
            detail = serde_json::json!({
                "pipeline": pipeline_name,
                "exit": res.exit_code,
                "force": git.get("force").cloned().unwrap_or(serde_json::Value::Bool(false)),
                "ref": git.get("ref").cloned().unwrap_or(serde_json::Value::String(String::new())),
                "old": git.get("old").cloned().unwrap_or(serde_json::Value::String(String::new())),
                "new": git.get("new").cloned().unwrap_or(serde_json::Value::String(String::new()))
            });
        }
    }
    if let Some(lora) = crate::adapt::parse_lora_marker(&res.stdout_log) {
        action = "adapt.lora";
        detail = serde_json::json!({
            "pipeline": pipeline_name,
            "exit": res.exit_code,
            "adapter": lora.get("adapter_name").cloned().unwrap_or(serde_json::Value::Null),
            "pairs_used": lora.get("pairs_used").cloned().unwrap_or(serde_json::Value::Null)
        });
    }
    publish_audit(&st, action, &repo_name, "", &detail.to_string()).await;
    if res.success {
        let ns = Path::new(&repo_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&repo_name)
            .to_string();
        let id = blake3::hash(format!("approve:{ns}:{}", now_ms()).as_bytes())
            .to_hex()
            .to_string();
        let hash = blake3::hash(approved_diff.as_bytes()).to_hex().to_string();
        let entry = ContextEntry {
            id: id.clone(),
            namespace: ns,
            entry_type: EntryType::Learned as i32,
            source_path: "memory/approved-diff".into(),
            content: approved_diff,
            content_hash: hash,
            embedding: Vec::new(),
            origin_node: st.cfg.node.id.clone(),
            updated_at_ms: now_ms(),
            ..Default::default()
        };
        if st.db.upsert_proto(&entry, true).await.is_ok() {
            let _ = st.db.set_trust_tier(&id, Some(2)).await;
        }
    }
    if !res.success {
        let st_learn = st.clone();
        let ns = Path::new(&repo_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&repo_name)
            .to_string();
        let err_snip: String = res.stderr_log.chars().take(2000).collect();
        let out_snip: String = res.stdout_log.chars().take(1000).collect();
        let pipe = pipeline_name.clone();
        tokio::spawn(async move {
            record_auto_lesson(
                &st_learn,
                &ns,
                &format!(
                    "Patch or pipeline `{pipe}` failed on repository `{ns}`.\nSTDERR:\n{err_snip}\nSTDOUT:\n{out_snip}\nDIFF:\n{diff_snip}"
                ),
            )
            .await;
        });
    }
    Ok(Json(
        serde_json::json!({ "success": res.success, "code": res.exit_code, "out": res.stdout_log, "err": res.stderr_log }),
    ))
}

async fn record_auto_lesson(st: &WebState, namespace: &str, raw_event: &str) {
    if namespace.trim().is_empty() {
        return;
    }
    let turns = [ChatTurn {
        role: "user".into(),
        text: raw_event.to_string(),
        attachments: vec![],
        tool_calls: vec![],
        tool_call_id: String::new(),
    }];
    let Ok(lesson) = st
        .models
        .generate(
            "",
            "Extract at most five reusable engineering invariants from this event. If it is a one-off failure with no lasting rule, reply NONE.",
            &turns,
        )
        .await
    else {
        return;
    };
    let lesson = lesson.trim().to_string();
    if lesson.is_empty() || lesson.eq_ignore_ascii_case("NONE") || lesson.chars().count() < 40 {
        return;
    }
    let emb = st.models.embed_text(&lesson).await.unwrap_or_default();
    let digest = blake3::hash(lesson.as_bytes()).to_hex().to_string();
    let id = blake3::hash(format!("auto-learn:{namespace}:{digest}").as_bytes())
        .to_hex()
        .to_string();
    let hash = digest.clone();
    let entry = ContextEntry {
        id,
        namespace: namespace.to_string(),
        entry_type: EntryType::Learned as i32,
        source_path: format!("memory/auto-{}", crate::text::until(&digest, 12)),
        content: lesson,
        content_hash: hash,
        embedding: emb,
        origin_node: st.cfg.node.id.clone(),
        updated_at_ms: now_ms(),
        ..Default::default()
    };
    let _ = st.db.upsert_proto(&entry, true).await;
    if channel_is_public(st, namespace).await {
        if let Some(url) = master_url(&st.cfg) {
            let env = SyncEnvelope {
                schema_version: 2,
                source_node: st.cfg.node.id.clone(),
                timestamp_ms: now_ms(),
                entries: vec![entry],
                ..Default::default()
            };
            let _ = hub::push_envelope(url, env, &st.cfg.node.id, st.node_key.as_ref()).await;
        }
    }
}

async fn handle_list_memory(
    State(st): State<Arc<WebState>>,
    Query(q): Query<MemListQuery>,
) -> Result<Json<Vec<crate::storage::MemoryItem>>, StatusCode> {
    st.db
        .list_channel_memory(&q.channel)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn handle_delete_memory(
    State(st): State<Arc<WebState>>,
    Query(q): Query<MemDelQuery>,
) -> Result<StatusCode, StatusCode> {
    st.db
        .delete_entry(&q.id)
        .await
        .map(|_| StatusCode::OK)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn handle_fork_thread(
    State(st): State<Arc<WebState>>,
    Json(req): Json<ForkThreadReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if channel_is_public(&st, &req.channel).await {
        if let Some(url) = master_url(&st.cfg) {
            if let Ok(env) = hub::query_namespace(url, &req.channel).await {
                for msg in env
                    .messages
                    .into_iter()
                    .filter(|m| m.thread_id == req.src_thread)
                {
                    let _ = st.db.append_message(&msg).await;
                }
            }
        }
    }
    let copied = st
        .db
        .fork_thread(
            &req.channel,
            &req.src_thread,
            &req.dst_thread,
            req.keep_head,
            req.keep_tail,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        serde_json::json!({ "copied": copied, "thread": req.dst_thread, "visibility": "private" }),
    ))
}

#[derive(Deserialize)]
struct OpenThreadReq {
    channel: String,
    seq: u64,
}

async fn handle_open_thread(
    State(st): State<Arc<WebState>>,
    Json(req): Json<OpenThreadReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let rows = st
        .db
        .load_shown(&req.channel, "main", 500)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let parent = rows
        .into_iter()
        .find(|m| m.message.seq == req.seq)
        .ok_or(StatusCode::NOT_FOUND)?;
    let public = channel_is_public(&st, &req.channel).await;
    let name = open_reply_thread(&st, &req.channel, &parent.message, public).await;
    Ok(Json(serde_json::json!({ "thread": name })))
}

#[derive(Deserialize)]
struct AliasReq {
    alias: String,
}

async fn handle_alias_get(State(st): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let alias = clean_alias(&st.db.get_setting("alias").await.unwrap_or_default());
    let display = if alias.is_empty() {
        st.cfg.node.id.clone()
    } else {
        alias.clone()
    };
    Json(serde_json::json!({
        "alias": alias,
        "node_id": st.cfg.node.id,
        "display": display
    }))
}

async fn handle_alias_set(
    State(st): State<Arc<WebState>>,
    Json(req): Json<AliasReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let alias = clean_alias(&req.alias);
    st.db
        .set_setting("alias", &alias)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let display = if alias.is_empty() {
        st.cfg.node.id.clone()
    } else {
        alias.clone()
    };
    Ok(Json(
        serde_json::json!({ "alias": alias, "display": display }),
    ))
}

#[derive(Deserialize)]
struct ChatPrefQuery {
    channel: String,
    #[serde(default)]
    thread: String,
}

#[derive(Deserialize)]
struct ChatPrefBody {
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default)]
    multi: bool,
    #[serde(default)]
    debate: bool,
    #[serde(default)]
    think: Option<bool>,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    roles_graph: bool,
    #[serde(default)]
    tools: Option<bool>,
}

async fn handle_chat_pref_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ChatPrefQuery>,
) -> Json<serde_json::Value> {
    let thread = if q.thread.is_empty() {
        "main"
    } else {
        &q.thread
    };
    let (models, multi) = st
        .db
        .get_chat_models(&q.channel, thread)
        .await
        .unwrap_or_default();
    let debate = st
        .db
        .get_setting(&debate_key(&q.channel, thread))
        .await
        .unwrap_or_default()
        == "1";
    let think = match st
        .db
        .get_setting(&think_key(&q.channel, thread))
        .await
        .unwrap_or_default()
        .as_str()
    {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    };
    let roles_graph = st
        .db
        .get_setting(&graph_key(&q.channel, thread))
        .await
        .unwrap_or_default()
        == "1";
    let reasoning_effort = st
        .db
        .get_setting(&effort_key(&q.channel, thread))
        .await
        .unwrap_or_default();
    let reasoning_effort = if reasoning_effort.is_empty() {
        None
    } else {
        Some(reasoning_effort)
    };
    let tools = match st
        .db
        .get_setting(&tools_key(&q.channel, thread))
        .await
        .unwrap_or_default()
        .as_str()
    {
        "0" => Some(false),
        "1" => Some(true),
        _ => None,
    };
    Json(
        serde_json::json!({ "models": models, "multi": multi, "debate": debate, "think": think, "reasoning_effort": reasoning_effort, "roles_graph": roles_graph, "tools": tools }),
    )
}

async fn handle_chat_pref_set(
    State(st): State<Arc<WebState>>,
    Json(req): Json<ChatPrefBody>,
) -> Result<StatusCode, StatusCode> {
    let thread = if req.thread.is_empty() {
        "main".to_string()
    } else {
        req.thread
    };
    let models: Vec<String> = req
        .models
        .into_iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    st.db
        .set_chat_models(
            &req.channel,
            &thread,
            &models,
            req.multi && models.len() > 1,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let _ = st
        .db
        .set_setting(
            &debate_key(&req.channel, &thread),
            if req.debate { "1" } else { "0" },
        )
        .await;
    let think_value = match req.think {
        Some(true) => "1",
        Some(false) => "0",
        None => "",
    };
    let _ = st
        .db
        .set_setting(&think_key(&req.channel, &thread), think_value)
        .await;
    let effort_value = req
        .reasoning_effort
        .as_deref()
        .and_then(crate::config::ReasoningEffort::parse)
        .map(|effort| effort.as_str())
        .unwrap_or("");
    let _ = st
        .db
        .set_setting(&effort_key(&req.channel, &thread), effort_value)
        .await;
    let _ = st
        .db
        .set_setting(
            &graph_key(&req.channel, &thread),
            if req.roles_graph { "1" } else { "0" },
        )
        .await;
    if let Some(on) = req.tools {
        let _ = st
            .db
            .set_setting(
                &tools_key(&req.channel, &thread),
                if on { "1" } else { "0" },
            )
            .await;
    }
    Ok(StatusCode::OK)
}

fn graph_key(channel: &str, thread: &str) -> String {
    setting_key("gv", &format!("{channel}\n{thread}"))
}

fn pipeline_key(channel: &str, thread: &str) -> String {
    setting_key("pg", &format!("{channel}\n{thread}"))
}

#[derive(Serialize, Deserialize, Clone)]
struct PipelinePreset {
    name: String,
    yaml: String,
}

async fn load_presets(st: &WebState) -> Vec<PipelinePreset> {
    let raw = st.db.get_setting("pg:library").await.unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

async fn store_presets(st: &WebState, presets: &[PipelinePreset]) -> Result<(), String> {
    let raw = serde_json::to_string(presets).map_err(|err| err.to_string())?;
    st.db
        .set_setting("pg:library", &raw)
        .await
        .map_err(|err| err.to_string())
}

fn preset_name_ok(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty()
        && name.len() <= 64
        && !name
            .chars()
            .any(|c| c.is_control() || c == '\n' || c == '\r')
}

async fn remember_preset(st: &WebState, graph: &crate::roles::RoleGraph) -> Result<(), String> {
    let name = graph.name.trim();
    if !preset_name_ok(name) {
        return Err("name the preset before saving it".into());
    }
    let yaml = crate::roles::to_yaml(graph);
    let mut presets = load_presets(st).await;
    if let Some(row) = presets.iter_mut().find(|row| row.name == name) {
        row.yaml = yaml;
    } else {
        presets.push(PipelinePreset {
            name: name.to_string(),
            yaml,
        });
        if presets.len() > 32 {
            presets.remove(0);
        }
    }
    store_presets(st, &presets).await
}

async fn freeze_graph(
    st: &WebState,
    channel: &str,
    thread: &str,
    selected: &[String],
    given: Option<crate::roles::RoleGraph>,
) -> Result<crate::roles::RoleGraph, String> {
    let graph = if let Some(given) = given {
        given
    } else {
        let yaml = st
            .db
            .get_setting(&pipeline_key(channel, thread))
            .await
            .unwrap_or_default();
        if yaml.trim().is_empty() {
            crate::roles::default_graph(selected)
        } else {
            crate::roles::from_yaml(&yaml)?
        }
    };
    let graph = crate::roles::bind_graph(&graph, selected)?;
    let yaml = crate::roles::to_yaml(&graph);
    st.db
        .set_setting(&pipeline_key(channel, thread), &yaml)
        .await
        .map_err(|err| err.to_string())?;
    if !graph.name.trim().is_empty() {
        let _ = remember_preset(st, &graph).await;
    }
    Ok(graph)
}

#[derive(Deserialize)]
struct PipelineQuery {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

async fn handle_pipeline_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<PipelineQuery>,
) -> Json<serde_json::Value> {
    let thread = if q.thread.trim().is_empty() {
        "main"
    } else {
        q.thread.trim()
    };
    let yaml = st
        .db
        .get_setting(&pipeline_key(&q.channel, thread))
        .await
        .unwrap_or_default();
    let graph = if yaml.trim().is_empty() {
        None
    } else {
        crate::roles::from_yaml(&yaml).ok()
    };
    let presets: Vec<serde_json::Value> = load_presets(&st)
        .await
        .into_iter()
        .filter_map(|row| {
            let graph = crate::roles::from_yaml(&row.yaml).ok()?;
            Some(serde_json::json!({ "name": row.name, "graph": graph }))
        })
        .collect();
    Json(serde_json::json!({ "ok": true, "yaml": yaml, "graph": graph, "presets": presets }))
}

#[derive(Deserialize)]
struct PipelineBody {
    #[serde(default)]
    op: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    graph: Option<crate::roles::RoleGraph>,
}

async fn handle_pipeline_post(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PipelineBody>,
) -> Json<serde_json::Value> {
    let thread = if body.thread.trim().is_empty() {
        "main"
    } else {
        body.thread.trim()
    };
    if body.op == "delete" {
        if !preset_name_ok(&body.name) {
            return Json(
                serde_json::json!({ "ok": false, "text": "name the preset before deleting it" }),
            );
        }
        let mut presets = load_presets(&st).await;
        presets.retain(|row| row.name != body.name.trim());
        if let Err(err) = store_presets(&st, &presets).await {
            return Json(serde_json::json!({ "ok": false, "text": err }));
        }
        return Json(serde_json::json!({ "ok": true }));
    }
    let Some(mut graph) = body.graph else {
        return Json(serde_json::json!({ "ok": false, "text": "the pipeline is missing" }));
    };
    if !body.name.trim().is_empty() {
        graph.name = body.name.trim().to_string();
    }
    if let Err(err) = crate::roles::validate_graph(&graph) {
        return Json(serde_json::json!({ "ok": false, "text": err }));
    }
    let yaml = crate::roles::to_yaml(&graph);
    if let Err(err) = st
        .db
        .set_setting(&pipeline_key(&body.channel, thread), &yaml)
        .await
    {
        return Json(serde_json::json!({ "ok": false, "text": err.to_string() }));
    }
    if !graph.name.trim().is_empty() {
        if let Err(err) = remember_preset(&st, &graph).await {
            return Json(serde_json::json!({ "ok": false, "text": err, "yaml": yaml }));
        }
    }
    Json(serde_json::json!({ "ok": true, "yaml": yaml, "graph": graph }))
}

fn think_key(channel: &str, thread: &str) -> String {
    setting_key("thk", &format!("{channel}\n{thread}"))
}

fn effort_key(channel: &str, thread: &str) -> String {
    setting_key("eff", &format!("{channel}\n{thread}"))
}

fn tools_key(channel: &str, thread: &str) -> String {
    setting_key("tls", &format!("{channel}\n{thread}"))
}

async fn handle_reindex(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ReindexQuery>,
) -> Result<StatusCode, StatusCode> {
    let Some(root) = &st.cfg.git.bare_repos_root else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let repos = discover_bare_repos(Path::new(root));
    let Some((_, repo_path)) = repos.into_iter().find(|(ns, _)| ns == &q.namespace) else {
        return Err(StatusCode::NOT_FOUND);
    };
    if let Ok(entries) = scan_bare_repo(&repo_path, &q.namespace) {
        for mut e in entries {
            if let Ok(emb) = st.models.embed_text(&e.content).await {
                e.embedding = emb;
            }
            let _ = st.db.upsert_proto(&e, false).await;
        }
    }
    Ok(StatusCode::OK)
}

async fn catalog_ids(st: &WebState) -> Vec<String> {
    let mut models = st.models.model_choices().await;
    if let Some(base) = master_http(&st.cfg) {
        if let Some(remote) = fetch_hub_config(base).await {
            for choice in remote.models {
                if !models.iter().any(|m| m.id == choice.id) {
                    models.push(choice);
                }
            }
        }
    }
    if master_http(&st.cfg).is_none() {
        append_exported_models(st, &mut models);
    }
    models.into_iter().map(|choice| choice.id).collect()
}

fn oai_fail(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    (
        status,
        Json(crate::openai_api::api_error(message, kind, code)),
    )
        .into_response()
}

#[derive(Deserialize)]
struct ModelStatusQuery {
    #[serde(default)]
    local: Option<String>,
}

async fn handle_model_status(
    State(st): State<Arc<WebState>>,
    Query(query): Query<ModelStatusQuery>,
) -> Json<serde_json::Value> {
    let mut rows = st.models.availability().await;
    let local_only = matches!(query.local.as_deref(), Some("1") | Some("true"));
    if !local_only {
        if let Some(base) = master_http(&st.cfg) {
            if let Some(remote) = fetch_hub_status(base).await {
                for row in remote {
                    if let Some(existing) = rows.iter_mut().find(|item| item.id == row.id) {
                        existing.status = row.status;
                    } else {
                        rows.push(row);
                    }
                }
            }
        }
        if master_http(&st.cfg).is_none() {
            merge_exported_status(&st, &mut rows).await;
        }
    }
    Json(serde_json::json!({ "models": rows }))
}

#[derive(Deserialize)]
struct BackendStatusQuery {
    #[serde(default)]
    model: String,
    #[serde(default)]
    local: Option<String>,
}

async fn handle_backend_status(
    State(st): State<Arc<WebState>>,
    Query(query): Query<BackendStatusQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let local_only = matches!(query.local.as_deref(), Some("1") | Some("true"));
    let status = if local_only {
        fetch_local_backend_status(&st, &query.model).await
    } else {
        fetch_backend_status(&st, &query.model).await
    };
    let Some(status) = status else {
        return Err(StatusCode::NOT_FOUND);
    };
    Ok(Json(serde_json::json!({
        "model": status.model,
        "context_window": status.window,
        "max_seq": status.max_seq,
        "last_decode_tok_s": status.decode_tps,
        "busy_slots": status.busy,
        "waiting_requests": status.waiting,
        "cached_tokens": status.kv,
        "gpu_memory_used": status.gpu_used,
        "gpu_memory_total": status.gpu_total,
        "effort": status.effort,
    })))
}

fn exported_window(st: &WebState, model: &str) -> Option<u32> {
    let now = now_ms();
    let guard = st.loads.lock().ok()?;
    guard.values().find_map(|host| {
        if now.saturating_sub(host.updated_ms) >= crate::journal::FRESH_MS {
            return None;
        }
        host.exported_windows
            .get(model)
            .copied()
            .filter(|window| *window > 0)
    })
}

async fn exported_windows_of(st: &WebState) -> HashMap<String, u32> {
    let exported = st.models.exported_ids().await;
    let mut out = HashMap::new();
    for choice in st.models.model_choices().await {
        if !exported.iter().any(|id| id == &choice.id) {
            continue;
        }
        if let Some(window) = choice.context_window.filter(|window| *window > 0) {
            out.insert(choice.id, window);
        }
    }
    out
}

async fn merge_exported_status(st: &WebState, rows: &mut Vec<crate::models::ModelStatus>) {
    let now = now_ms();
    let hosts: Vec<(String, Vec<String>)> = {
        let Ok(guard) = st.loads.lock() else {
            return;
        };
        guard
            .values()
            .filter(|host| now.saturating_sub(host.updated_ms) < crate::journal::FRESH_MS)
            .map(|host| (host.node.clone(), host.exported.clone()))
            .collect()
    };
    let mut jobs = Vec::new();
    for (node, exported) in hosts {
        let base = neighbor_base(st, &node);
        jobs.push(async move {
            let remote = match base {
                Some(base) => fetch_node_status(&base).await,
                None => None,
            };
            (exported, remote)
        });
    }
    for (exported, remote) in futures_join(jobs).await {
        for id in exported {
            let probed = remote.as_ref().and_then(|list| {
                list.iter()
                    .find(|row| row.id == id)
                    .map(|row| row.status.clone())
            });
            let status = probed.unwrap_or_else(|| "unknown".into());
            if let Some(existing) = rows.iter_mut().find(|row| row.id == id) {
                existing.status = status;
            } else {
                rows.push(crate::models::ModelStatus { id, status });
            }
        }
    }
}

async fn futures_join<T>(jobs: Vec<impl std::future::Future<Output = T>>) -> Vec<T> {
    let mut out = Vec::with_capacity(jobs.len());
    for job in jobs {
        out.push(job.await);
    }
    out
}

async fn fetch_hub_status(base: &str) -> Option<Vec<crate::models::ModelStatus>> {
    fetch_status_url(
        &format!("{}/api/model-status", base.trim_end_matches('/')),
        20,
    )
    .await
}

async fn fetch_node_status(base: &str) -> Option<Vec<crate::models::ModelStatus>> {
    fetch_status_url(
        &format!("{}/api/model-status?local=1", base.trim_end_matches('/')),
        8,
    )
    .await
}

async fn fetch_status_url(url: &str, secs: u64) -> Option<Vec<crate::models::ModelStatus>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(secs))
        .build()
        .ok()?;
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    serde_json::from_value(body.get("models")?.clone()).ok()
}

async fn handle_oai_models(State(st): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let ids = catalog_ids(&st).await;
    Json(crate::openai_api::model_list(
        &ids,
        crate::openai_api::now_secs(),
    ))
}

async fn handle_oai_model(
    State(st): State<Arc<WebState>>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let id = id.trim_start_matches('/').to_string();
    let ids = catalog_ids(&st).await;
    if ids.iter().any(|known| known == &id) {
        Json(crate::openai_api::model_object(
            &id,
            crate::openai_api::now_secs(),
        ))
        .into_response()
    } else {
        oai_fail(
            StatusCode::NOT_FOUND,
            &format!("model `{id}` is not in this daemon's catalog"),
            "invalid_request_error",
            "model_not_found",
        )
    }
}

async fn handle_oai_missing() -> Response {
    oai_fail(
        StatusCode::NOT_FOUND,
        "this daemon serves /v1/models, /v1/chat/completions, /v1/completions, /v1/embeddings, and /v1/responses",
        "invalid_request_error",
        "unknown_url",
    )
}

fn oai_sampling(body: &serde_json::Value) -> crate::config::Sampling {
    crate::config::Sampling {
        temperature: body
            .get("temperature")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        top_p: body.get("top_p").and_then(|v| v.as_f64()).map(|v| v as f32),
        max_tokens: body
            .get("max_tokens")
            .or_else(|| body.get("max_completion_tokens"))
            .and_then(|v| v.as_u64())
            .map(|v| v as u32),
        frequency_penalty: body
            .get("frequency_penalty")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        presence_penalty: body
            .get("presence_penalty")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        reasoning_effort: body
            .get("reasoning_effort")
            .and_then(|v| v.as_str())
            .and_then(crate::config::ReasoningEffort::parse),
        ..crate::config::Sampling::default()
    }
}

fn oai_turns(messages: &serde_json::Value) -> (String, Vec<ChatTurn>) {
    let mut system = String::new();
    let mut turns = Vec::new();
    let Some(rows) = messages.as_array() else {
        return (system, turns);
    };
    for row in rows {
        let role = row.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let text =
            crate::openai_api::message_text(row.get("content").unwrap_or(&serde_json::Value::Null));
        if role == "system" {
            if !system.is_empty() {
                system.push('\n');
            }
            system.push_str(&text);
            continue;
        }
        turns.push(ChatTurn {
            role: role.to_string(),
            text,
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        });
    }
    (system, turns)
}

async fn oai_context(st: &WebState, model: &str, last_user: &str) -> (String, String) {
    if let Some(channel) = model.strip_prefix("channel:") {
        let ctx = prompt_for(st, channel, "main", last_user, "", "")
            .await
            .unwrap_or_default();
        (String::new(), ctx)
    } else {
        (model.to_string(), String::new())
    }
}

async fn oai_generate(
    st: &WebState,
    model: &str,
    system: &str,
    turns: &[ChatTurn],
    sampling: crate::config::Sampling,
) -> anyhow::Result<String> {
    if let Some(base) = route_base(st, model).await {
        let (tx, _rx) = tokio::sync::mpsc::channel::<StreamEvent>(8);
        let (text, _) = relay_complete(
            &base,
            model,
            system,
            turns,
            tx,
            None,
            sampling,
            crate::config::Sampling::default(),
        )
        .await?;
        return Ok(text);
    }
    st.models
        .generate_sampled(model, system, turns, sampling)
        .await
}

async fn handle_oai_chat(
    State(st): State<Arc<WebState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let (system, turns) = oai_turns(body.get("messages").unwrap_or(&serde_json::Value::Null));
    if turns.is_empty() {
        return oai_fail(
            StatusCode::BAD_REQUEST,
            "messages must contain at least one turn",
            "invalid_request_error",
            "invalid_messages",
        );
    }
    let last_user = turns
        .iter()
        .rev()
        .find(|turn| turn.role == "user")
        .map(|turn| turn.text.as_str())
        .unwrap_or("");
    let (model_ref, ctx) = oai_context(&st, &model, last_user).await;
    let system = if ctx.is_empty() { system } else { ctx };
    let sampling = oai_sampling(&body);
    let stream = body
        .get("stream")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let shown = if model_ref.is_empty() {
        st.models.default_model().await
    } else {
        model_ref.clone()
    };
    let id = format!("chatcmpl-{}", crate::openai_api::now_secs());
    if stream {
        return oai_chat_stream(st, model_ref, system, turns, sampling, id, shown).await;
    }
    match oai_generate(&st, &model_ref, &system, &turns, sampling).await {
        Ok(reply) => Json(crate::openai_api::chat_completion(
            &id,
            &shown,
            &reply,
            crate::openai_api::now_secs(),
        ))
        .into_response(),
        Err(err) => oai_fail(
            StatusCode::BAD_GATEWAY,
            &err.to_string(),
            "api_error",
            "upstream_error",
        ),
    }
}

async fn oai_chat_stream(
    st: Arc<WebState>,
    model_ref: String,
    system: String,
    turns: Vec<ChatTurn>,
    sampling: crate::config::Sampling,
    id: String,
    shown: String,
) -> Response {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamEvent>(32);
    let (out, rx_out) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(32);
    let created = crate::openai_api::now_secs();
    tokio::spawn(async move {
        let role = crate::openai_api::chat_chunk(&id, &shown, "", true, None, created);
        let _ = out.send(Ok(Event::default().data(role.to_string()))).await;
        let remote = route_base(&st, &model_ref).await;
        let call = async {
            if let Some(hub) = remote {
                relay_complete(
                    &hub,
                    &model_ref,
                    &system,
                    &turns,
                    tx,
                    None,
                    sampling,
                    crate::config::Sampling::default(),
                )
                .await
            } else {
                st.models
                    .stream_sampled(&model_ref, &system, &turns, sampling, tx)
                    .await
            }
        };
        tokio::pin!(call);
        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Some(StreamEvent::Delta { text, .. }) => {
                            let chunk = crate::openai_api::chat_chunk(&id, &shown, &text, false, None, created);
                            if out.send(Ok(Event::default().data(chunk.to_string()))).await.is_err() {
                                break;
                            }
                        }
                        Some(_) => {}
                        None => break,
                    }
                }
                finished = &mut call => {
                    while let Ok(event) = rx.try_recv() {
                        if let StreamEvent::Delta { text, .. } = event {
                            let chunk = crate::openai_api::chat_chunk(&id, &shown, &text, false, None, created);
                            let _ = out.send(Ok(Event::default().data(chunk.to_string()))).await;
                        }
                    }
                    if let Err(err) = finished {
                        let chunk = crate::openai_api::api_error(&err.to_string(), "api_error", "upstream_error");
                        let _ = out.send(Ok(Event::default().data(chunk.to_string()))).await;
                    }
                    let done = crate::openai_api::chat_chunk(&id, &shown, "", false, Some("stop"), created);
                    let _ = out.send(Ok(Event::default().data(done.to_string()))).await;
                    let _ = out.send(Ok(Event::default().data("[DONE]"))).await;
                    break;
                }
            }
        }
    });
    Sse::new(ReceiverStream::new(rx_out))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn handle_oai_completions(
    State(st): State<Arc<WebState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let prompts =
        crate::openai_api::prompt_texts(body.get("prompt").unwrap_or(&serde_json::Value::Null));
    if prompts.is_empty() {
        return oai_fail(
            StatusCode::BAD_REQUEST,
            "prompt is required",
            "invalid_request_error",
            "invalid_prompt",
        );
    }
    let prompt = prompts.join("\n");
    let (model_ref, ctx) = oai_context(&st, &model, &prompt).await;
    let turns = [ChatTurn {
        role: "user".into(),
        text: prompt,
        attachments: vec![],
        tool_calls: vec![],
        tool_call_id: String::new(),
    }];
    match oai_generate(&st, &model_ref, &ctx, &turns, oai_sampling(&body)).await {
        Ok(reply) => {
            let shown = if model_ref.is_empty() {
                st.models.default_model().await
            } else {
                model_ref
            };
            Json(crate::openai_api::completion(
                &format!("cmpl-{}", crate::openai_api::now_secs()),
                &shown,
                &reply,
                crate::openai_api::now_secs(),
            ))
            .into_response()
        }
        Err(err) => oai_fail(
            StatusCode::BAD_GATEWAY,
            &err.to_string(),
            "api_error",
            "upstream_error",
        ),
    }
}

async fn handle_oai_embeddings(
    State(st): State<Arc<WebState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let inputs =
        crate::openai_api::embed_inputs(body.get("input").unwrap_or(&serde_json::Value::Null));
    if inputs.is_empty() {
        return oai_fail(
            StatusCode::BAD_REQUEST,
            "input is required",
            "invalid_request_error",
            "invalid_input",
        );
    }
    let mut vectors = Vec::new();
    for input in &inputs {
        match st.models.embed_text(input).await {
            Ok(vector) if !vector.is_empty() => vectors.push(vector),
            Ok(_) => {
                return oai_fail(
                    StatusCode::BAD_GATEWAY,
                    "embeddings are not available on this daemon",
                    "api_error",
                    "embeddings_unavailable",
                )
            }
            Err(err) => {
                return oai_fail(
                    StatusCode::BAD_GATEWAY,
                    &err.to_string(),
                    "api_error",
                    "upstream_error",
                )
            }
        }
    }
    let shown = if model.is_empty() {
        "embed".into()
    } else {
        model
    };
    Json(crate::openai_api::embedding_list(&shown, &vectors)).into_response()
}

async fn handle_oai_responses(
    State(st): State<Arc<WebState>>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let model = body
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let input = body
        .get("input")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let text = if input.is_string() || input.is_array() {
        crate::openai_api::prompt_texts(&input).join("\n")
    } else {
        crate::openai_api::message_text(&input)
    };
    if text.trim().is_empty() {
        return oai_fail(
            StatusCode::BAD_REQUEST,
            "input is required",
            "invalid_request_error",
            "invalid_input",
        );
    }
    let (model_ref, ctx) = oai_context(&st, &model, &text).await;
    let turns = [ChatTurn {
        role: "user".into(),
        text,
        attachments: vec![],
        tool_calls: vec![],
        tool_call_id: String::new(),
    }];
    match oai_generate(&st, &model_ref, &ctx, &turns, oai_sampling(&body)).await {
        Ok(reply) => {
            let shown = if model_ref.is_empty() {
                st.models.default_model().await
            } else {
                model_ref
            };
            Json(serde_json::json!({
                "id": format!("resp-{}", crate::openai_api::now_secs()),
                "object": "response",
                "model": shown,
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": reply }]
                }]
            }))
            .into_response()
        }
        Err(err) => oai_fail(
            StatusCode::BAD_GATEWAY,
            &err.to_string(),
            "api_error",
            "upstream_error",
        ),
    }
}

fn retrieval_budget(cfg: &AppConfig, model: &str) -> (usize, usize, usize) {
    let budget = cfg.ir_char_budget_for(model) as usize;
    let top_k = (budget / 6_000).clamp(4, 12);
    let chunk = (budget / 3).clamp(3_000, 16_000);
    (top_k, budget, chunk)
}

/// First prompt is a slice. `read` and `grep` fences pull the rest.
fn disclosure_budget(cfg: &AppConfig, model: &str) -> (usize, usize, usize) {
    let (top_k, budget, chunk) = retrieval_budget(cfg, model);
    ((top_k / 2).max(3), budget / 2, (chunk / 2).max(2_000))
}

async fn role_seat(st: &WebState, role: crate::roles::Role) -> String {
    let custom = st
        .db
        .get_setting(&format!("pr:role:{}", role.as_str()))
        .await
        .unwrap_or_default();
    crate::roles::seat_text(role, &custom)
}

async fn channel_is_freestyle(st: &WebState, channel: &str) -> bool {
    let public = channel_is_public(st, channel).await;
    let has_repo = crate::sandbox::repo_for_channel(&st.cfg, channel, public).is_some();
    crate::templates::freestyle_chat(channel, has_repo)
}

async fn role_preamble(
    st: &WebState,
    role: crate::roles::Role,
    channel: &str,
    debate: bool,
    roles_graph: bool,
) -> String {
    let custom = st
        .db
        .get_setting(&format!("pr:role:{}", role.as_str()))
        .await
        .unwrap_or_default();
    let freestyle = channel_is_freestyle(st, channel).await;
    if crate::templates::wants_role_templates(debate, roles_graph, freestyle) {
        return crate::roles::seat_text(role, &custom);
    }
    if freestyle && (debate || roles_graph) && !custom.trim().is_empty() {
        return custom.trim().to_string();
    }
    String::new()
}

fn with_role_preamble(ctx: &str, preamble: &str) -> String {
    if preamble.trim().is_empty() {
        ctx.to_string()
    } else {
        format!("{ctx}\n\n{preamble}")
    }
}

fn tool_trace(pages: &str) -> String {
    let mut out = Vec::new();
    if let Some(oid) = pages.lines().find_map(|line| line.strip_prefix("tree ")) {
        if !oid.trim().is_empty() {
            out.push(format!("tree {}", oid.trim()));
        }
    }
    let mut header = String::new();
    let mut body = String::new();
    let flush = |header: &str, body: &str, out: &mut Vec<String>| {
        if header.is_empty() {
            return;
        }
        let low = body.to_ascii_lowercase();
        let lines = body
            .lines()
            .filter(|line| !line.trim().is_empty() && !line.contains("…["))
            .count();
        let outcome = if body.trim().is_empty()
            || low.contains("not found")
            || low.contains("no source")
            || low.contains("no matches")
        {
            "no source returned".to_string()
        } else if body.contains("showing lines")
            || body.contains("truncated")
            || body.contains("file continues")
        {
            format!("{lines} lines, file continues")
        } else {
            format!("{lines} lines")
        };
        out.push(format!("{header}: {outcome}"));
    };
    for line in pages.lines() {
        if let Some(rest) = line.strip_prefix("### ") {
            flush(&header, &body, &mut out);
            header = rest.trim().to_string();
            body.clear();
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    flush(&header, &body, &mut out);
    out.join("\n")
}

fn lookup_pages_have_fresh_body(pages: &str) -> bool {
    let (_, bodies) = native_tool_bodies(pages);
    bodies.iter().any(|body| {
        let text = body.lines().skip(1).collect::<Vec<_>>().join("\n");
        let trimmed = text.trim();
        !trimmed.is_empty()
            && !trimmed.starts_with("already read")
            && !trimmed.starts_with("already ran")
            && !trimmed.starts_with("evicted")
            && trimmed != "already answered in this turn"
    })
}

fn native_tool_bodies(pages: &str) -> (Option<String>, Vec<String>) {
    let mut tree = None;
    let mut bodies = Vec::new();
    let mut current: Option<String> = None;
    for line in pages.lines() {
        if current.is_none() {
            if let Some(oid) = line.strip_prefix("tree ") {
                let oid = oid.trim();
                if !oid.is_empty() {
                    tree = Some(oid.to_string());
                }
                continue;
            }
        }
        if let Some(rest) = line.strip_prefix("### ") {
            if let Some(body) = current.take() {
                bodies.push(body);
            }
            current = Some(format!("### {rest}"));
            continue;
        }
        if let Some(body) = current.as_mut() {
            if !body.is_empty() {
                body.push('\n');
            }
            body.push_str(line);
        }
    }
    if let Some(body) = current {
        bodies.push(body);
    }
    (tree, bodies)
}

fn native_tool_result(tree: Option<&str>, body: Option<&str>) -> String {
    let mut text = body.unwrap_or("tool result missing").trim().to_string();
    if text.is_empty() {
        text = "tool result missing".into();
    }
    match tree.map(str::trim).filter(|oid| !oid.is_empty()) {
        Some(oid) => format!("tree {oid}\n{text}"),
        None => text,
    }
}

async fn prompt_for(
    st: &WebState,
    channel: &str,
    thread: &str,
    query: &str,
    model: &str,
    message_override: &str,
) -> Result<String, StatusCode> {
    let choices = st.models.model_choices().await;
    if model.split('/').next() == Some("google")
        || choices
            .iter()
            .any(|choice| choice.id == model && choice.kind == "google")
    {
        return Ok(
            "Answer from the web result only. Do not invent repository source. \
             A short summary of the recent chat is included in the search."
                .into(),
        );
    }
    let public = channel_is_public(st, channel).await;
    let has_repo = crate::sandbox::repo_for_channel(&st.cfg, channel, public).is_some();
    let freestyle = crate::templates::freestyle_chat(channel, has_repo);
    let (entries, outline_dir) = if freestyle {
        (Vec::new(), None)
    } else {
        collect_channel_entries(st, channel).await
    };
    let q_emb = st.models.embed_text(query).await.unwrap_or_default();
    let (top_k, budget, chunk) = if crate::browse::wants_code(query) {
        retrieval_budget(&st.cfg, model)
    } else {
        disclosure_budget(&st.cfg, model)
    };
    let mut mapped = map_entries(&entries);
    if let Ok(tiers) = st.db.trust_tiers(None).await {
        for entry in &mut mapped {
            if let Some(tier) = tiers.get(&entry.id) {
                entry.trust_tier = *tier;
            }
        }
    }
    crate::quarantine::keep_production(channel, &mut mapped);
    if let Ok(scores) = st.db.entry_scores().await {
        for entry in &mut mapped {
            if let Some(score) = scores.get(&entry.id) {
                entry.utility = if *score < -3 {
                    0.0
                } else {
                    (*score as f32).max(0.2)
                };
            }
        }
    }
    let now = now_ms();
    let half = st.cfg.adapt.learned_half_life_days;
    for entry in &mut mapped {
        if entry.entry_type == ENTRY_LEARNED || entry.entry_type == ENTRY_EXEMPLAR {
            entry.utility = decayed_utility(entry.utility, entry.updated_at_ms, now, half);
        }
    }
    let rules = if freestyle {
        crate::repo_rules::Snapshot::default()
    } else {
        load_turn_rules(st, channel, thread, query).await
    };
    let mut used = Vec::new();
    let retrieved = assemble_context(
        &mapped,
        query,
        &q_emb,
        top_k,
        budget,
        chunk,
        &mut used,
        &rules.loaded,
    );
    let _ = st.db.bump_hits(&used).await;
    let knowledge = if freestyle {
        String::new()
    } else {
        crate::knowledge::prompt_block(&st.db, &st.cfg, channel, query)
            .await
            .unwrap_or_default()
    };
    let mut outline = String::new();
    if let Some(dir) = outline_dir {
        outline = project_outline(&st.cfg, dir).await;
    }
    let mut text = if freestyle {
        String::new()
    } else {
        let ir = ir_for_turn(st, channel, thread, query, model).await;
        let mut text = if ir.text.trim().is_empty() {
            let mut body = coding_preamble(channel);
            if !rules.block.is_empty() {
                body.push_str("\n\n");
                body.push_str(&rules.block);
            }
            if !outline.is_empty() {
                body.push_str("\n\n");
                body.push_str(&outline);
            }
            if !retrieved.is_empty() {
                body.push_str("\n\n");
                body.push_str(&retrieved);
            }
            if !rules.named.is_empty() {
                body.push_str("\n\n");
                body.push_str(&rules.named);
            }
            body
        } else {
            let mut body = coding_preamble(channel);
            if !rules.block.is_empty() {
                body.push_str("\n\n");
                body.push_str(&rules.block);
            }
            body.push_str("\n\n");
            body.push_str(&ir.text);
            body
        };
        let tools = crate::templates::tools();
        if !tools.trim().is_empty() {
            text.push_str("\n\n");
            text.push_str(tools.trim());
            text.push('\n');
        }
        text
    };
    if !knowledge.trim().is_empty() {
        text.push_str("\n\n");
        text.push_str(&knowledge);
    }
    let general = st.db.get_setting("pr:general").await.unwrap_or_default();
    let machine = st.db.get_setting("pr:node").await.unwrap_or_default();
    let chat_key = setting_key("prc", &format!("{channel}\n{thread}"));
    let chat = st.db.get_setting(&chat_key).await.unwrap_or_default();
    let mut head = String::new();
    if !general.trim().is_empty() {
        head.push_str(general.trim());
        head.push_str("\n\n");
    }
    for (label, body) in [
        ("This machine", machine),
        ("This chat", chat),
        ("This message", message_override.to_string()),
    ] {
        if !body.trim().is_empty() {
            head.push_str(&format!("## {label}\n{}\n\n", body.trim()));
        }
    }
    if !general.trim().is_empty() {
        text = format!("@@PROMPT@@\n{head}{text}");
    } else if !head.is_empty() {
        text = format!("{head}{text}");
    }
    if crate::calendar::wants_agenda(query) {
        if let Some(agenda) = load_agenda(&st.cfg).await {
            text.push_str("\n\n## Agenda\n");
            text.push_str(&agenda);
        }
    }
    Ok(text)
}

#[derive(Deserialize)]
struct IrRequest {
    channel: String,
    #[serde(default)]
    git_ref: String,
    #[serde(default)]
    query: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    char_budget: u32,
    #[serde(default)]
    op: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    start_line: u32,
    #[serde(default)]
    end_line: u32,
}

#[derive(Deserialize)]
struct PromptBody {
    #[serde(default)]
    op: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

#[derive(Serialize, Deserialize, Clone)]
struct SavedPrompt {
    name: String,
    body: String,
}

fn prompt_scope_key(scope: &str, role: &str, channel: &str, thread: &str) -> Option<String> {
    match scope {
        "general" => Some("pr:general".into()),
        "node" | "machine" => Some("pr:node".into()),
        "chat" => Some(setting_key("prc", &format!("{channel}\n{thread}"))),
        "role" => crate::roles::parse_role(role).map(|role| format!("pr:role:{}", role.as_str())),
        _ => None,
    }
}

async fn handle_prompts_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Json<serde_json::Value> {
    let channel = q.get("channel").map(String::as_str).unwrap_or("");
    let thread = q.get("thread").map(String::as_str).unwrap_or("main");
    let saved = load_saved_prompts(&st).await;
    let chat = st
        .db
        .get_setting(&setting_key("prc", &format!("{channel}\n{thread}")))
        .await
        .unwrap_or_default();
    let mut roles = serde_json::Map::new();
    for role in ["hub", "coder", "reviewer", "assistant", "architect"] {
        let body = st
            .db
            .get_setting(&format!("pr:role:{role}"))
            .await
            .unwrap_or_default();
        roles.insert(role.into(), serde_json::Value::String(body));
    }
    let builtins = [
        (
            "config",
            "General prompt from config",
            st.cfg.models.system_prompt.clone(),
        ),
        ("hub", "Hub template", crate::roles::Role::Hub.preamble()),
        (
            "coder",
            "Coder template",
            crate::roles::Role::Coder.preamble(),
        ),
        (
            "reviewer",
            "Reviewer template",
            crate::roles::Role::Reviewer.preamble(),
        ),
        (
            "assistant",
            "Assistant template",
            crate::roles::Role::Assistant.preamble(),
        ),
        (
            "architect",
            "Architect template",
            crate::roles::Role::Architect.preamble(),
        ),
    ];
    Json(serde_json::json!({
        "config": st.cfg.models.system_prompt,
        "builtins": builtins.iter().map(|(id, label, body)| serde_json::json!({"id": id, "label": label, "body": body})).collect::<Vec<_>>(),
        "saved": saved,
        "active": {
            "general": st.db.get_setting("pr:general").await.unwrap_or_default(),
            "node": st.db.get_setting("pr:node").await.unwrap_or_default(),
            "chat": chat,
            "roles": roles,
        }
    }))
}

async fn handle_prompts_post(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PromptBody>,
) -> Result<StatusCode, StatusCode> {
    let op = body.op.trim();
    if op == "save" {
        let name = body.name.trim();
        if name.is_empty() || name.len() > 80 {
            return Err(StatusCode::BAD_REQUEST);
        }
        let mut saved = load_saved_prompts(&st).await;
        if let Some(row) = saved
            .iter_mut()
            .find(|row| row.name.eq_ignore_ascii_case(name))
        {
            row.body = body.body;
        } else {
            saved.push(SavedPrompt {
                name: name.to_string(),
                body: body.body,
            });
        }
        let raw = serde_json::to_string(&saved).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        st.db
            .set_setting("pr:library", &raw)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(StatusCode::OK);
    }
    if op == "delete" {
        let name = body.name.trim();
        let saved: Vec<SavedPrompt> = load_saved_prompts(&st)
            .await
            .into_iter()
            .filter(|row| !row.name.eq_ignore_ascii_case(name))
            .collect();
        let raw = serde_json::to_string(&saved).unwrap_or_else(|_| "[]".into());
        st.db
            .set_setting("pr:library", &raw)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        return Ok(StatusCode::OK);
    }
    let Some(key) = prompt_scope_key(&body.scope, &body.role, &body.channel, &body.thread) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    st.db
        .set_setting(&key, body.body.trim())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::OK)
}

async fn load_saved_prompts(st: &WebState) -> Vec<SavedPrompt> {
    let raw = st.db.get_setting("pr:library").await.unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

#[derive(Deserialize, Serialize)]
struct RepoRulesRequest {
    channel: String,
    #[serde(default)]
    git_ref: String,
    #[serde(default)]
    query: String,
}

async fn handle_repo_rules(
    State(st): State<Arc<WebState>>,
    Json(req): Json<RepoRulesRequest>,
) -> axum::response::Response {
    let public = channel_is_public(&st, &req.channel).await;
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, &req.channel, public) else {
        return (StatusCode::NOT_FOUND, "no repository for this channel").into_response();
    };
    let git_ref = req.git_ref.clone();
    let query = req.query.clone();
    let snap = tokio::task::spawn_blocking(move || {
        crate::repo_rules::load_snapshot(&repo, &git_ref, &query)
    })
    .await
    .unwrap_or_default();
    Json(serde_json::json!({
        "block": snap.block,
        "loaded": snap.loaded,
        "named": snap.named,
    }))
    .into_response()
}

async fn load_turn_rules(
    st: &WebState,
    channel: &str,
    thread: &str,
    query: &str,
) -> crate::repo_rules::Snapshot {
    let key = setting_key("br", &format!("{channel}\n{thread}"));
    let git_ref = st.db.get_setting(&key).await.unwrap_or_default();
    let public = channel_is_public(st, channel).await;
    if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
        let query = query.to_string();
        return tokio::task::spawn_blocking(move || {
            crate::repo_rules::load_snapshot(&repo, &git_ref, &query)
        })
        .await
        .unwrap_or_default();
    }
    let Some(base) = master_http(&st.cfg) else {
        return crate::repo_rules::Snapshot::default();
    };
    fetch_repo_rules(base, channel, &git_ref, query).await
}

async fn fetch_repo_rules(
    base: &str,
    channel: &str,
    git_ref: &str,
    query: &str,
) -> crate::repo_rules::Snapshot {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = format!("{}/api/internal/repo-rules", base.trim_end_matches('/'));
    let Ok(resp) = client
        .post(url)
        .json(&serde_json::json!({
            "channel": channel,
            "git_ref": git_ref,
            "query": query,
        }))
        .send()
        .await
    else {
        return crate::repo_rules::Snapshot::default();
    };
    if !resp.status().is_success() {
        return crate::repo_rules::Snapshot::default();
    }
    let Ok(value) = resp.json::<serde_json::Value>().await else {
        return crate::repo_rules::Snapshot::default();
    };
    crate::repo_rules::Snapshot {
        block: value
            .get("block")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        loaded: value
            .get("loaded")
            .and_then(|v| v.as_array())
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| row.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default(),
        named: value
            .get("named")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}

async fn handle_ir(
    State(st): State<Arc<WebState>>,
    Json(req): Json<IrRequest>,
) -> axum::response::Response {
    let public = channel_is_public(&st, &req.channel).await;
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, &req.channel, public) else {
        return (StatusCode::NOT_FOUND, "no repository for this channel").into_response();
    };
    let git_ref = if req.git_ref.trim().is_empty() {
        "HEAD"
    } else {
        req.git_ref.trim()
    };
    if req.op == "grep" {
        let text = crate::ir::grep_repo(&repo, git_ref, &req.query)
            .unwrap_or_else(|| "could not search the repository".into());
        return (StatusCode::OK, text).into_response();
    }
    if req.op == "range" || req.op == "symbol" {
        let spec = if req.op == "symbol" {
            req.query.clone()
        } else if req.end_line > 0 {
            format!("{}:{}-{}", req.path, req.start_line.max(1), req.end_line)
        } else {
            req.path.clone()
        };
        let text = crate::ir::read_range(
            &repo,
            git_ref,
            spec_path(&spec),
            spec_start(&spec),
            spec_end(&spec),
        )
        .unwrap_or_else(|| "that span is not in the indexed tree".into());
        return (StatusCode::OK, text).into_response();
    }
    let role = if req.role.trim().is_empty() {
        crate::roles::infer_role(&req.model).as_str().to_string()
    } else {
        req.role.clone()
    };
    let budget = if req.char_budget > 0 {
        Some(req.char_budget)
    } else {
        Some(st.cfg.ir_char_budget_for(&req.model))
    };
    let prepared = crate::ir::materialize(
        st.db.clone(),
        &repo,
        &req.channel,
        git_ref,
        &req.query,
        &role,
        &req.model,
        budget,
        &st.cfg.node.id,
        &req.channel,
    )
    .await;
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/vnd.xmesh.ir")],
        prepared.binary,
    )
        .into_response()
}

fn spec_path(spec: &str) -> &str {
    spec.rsplit_once(':')
        .map(|(path, _)| path)
        .unwrap_or(spec)
        .trim()
}

fn spec_start(spec: &str) -> u32 {
    crate::browse::parse_read_spec(spec)
        .ok()
        .and_then(|(_, range)| range.map(|(start, _)| start as u32))
        .unwrap_or(1)
}

fn spec_end(spec: &str) -> u32 {
    crate::browse::parse_read_spec(spec)
        .ok()
        .and_then(|(_, range)| range.map(|(_, end)| end as u32))
        .unwrap_or(u32::MAX)
}

async fn ir_for_turn(
    st: &WebState,
    channel: &str,
    thread: &str,
    query: &str,
    model: &str,
) -> crate::ir::Prepared {
    if !crate::browse::wants_code(query) {
        return crate::ir::Prepared::default();
    }
    let role = crate::roles::infer_role(model).as_str();
    let key = setting_key("br", &format!("{channel}\n{thread}"));
    let git_ref = st.db.get_setting(&key).await.unwrap_or_default();
    let public = channel_is_public(st, channel).await;
    let budget = st.cfg.ir_char_budget_for(model);
    let prepared = if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
        crate::ir::materialize(
            st.db.clone(),
            &repo,
            channel,
            &git_ref,
            query,
            role,
            model,
            Some(budget),
            &st.cfg.node.id,
            channel,
        )
        .await
    } else if let Some(base) = master_http(&st.cfg) {
        fetch_ir(
            base,
            channel,
            &git_ref,
            query,
            role,
            model,
            budget,
            &st.cfg.node.id,
        )
        .await
    } else {
        crate::ir::Prepared::default()
    };
    if !prepared.spans.is_empty() {
        if let Ok(mut guard) = st.ir_spans.lock() {
            guard.insert(channel.to_string(), prepared.spans.clone());
        }
    }
    prepared
}

async fn fetch_ir_grep(base: &str, channel: &str, git_ref: &str, needle: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .build()
        .ok()?;
    let resp = client
        .post(format!("{}/api/internal/ir", base.trim_end_matches('/')))
        .json(&serde_json::json!({
            "op": "grep",
            "channel": channel,
            "git_ref": git_ref,
            "query": needle,
        }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let text = resp.text().await.ok()?;
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

async fn fetch_ir_text(base: &str, channel: &str, git_ref: &str, spec: &str) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .ok()?;
    let url = format!("{}/api/internal/ir", base.trim_end_matches('/'));
    let resp = client
        .post(url)
        .json(&serde_json::json!({
            "op": "range",
            "channel": channel,
            "git_ref": git_ref,
            "path": spec_path(spec),
            "start_line": spec_start(spec),
            "end_line": spec_end(spec),
        }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.text().await.ok()
}

async fn fetch_ir(
    base: &str,
    channel: &str,
    git_ref: &str,
    query: &str,
    role: &str,
    model: &str,
    char_budget: u32,
    node_id: &str,
) -> crate::ir::Prepared {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let url = format!("{}/api/internal/ir", base.trim_end_matches('/'));
    let Ok(resp) = client
        .post(url)
        .json(&serde_json::json!({
            "channel": channel,
            "git_ref": git_ref,
            "query": query,
            "role": role,
            "model": model,
            "char_budget": char_budget,
        }))
        .send()
        .await
    else {
        return crate::ir::Prepared::default();
    };
    if !resp.status().is_success() {
        return crate::ir::Prepared::default();
    }
    let Ok(bytes) = resp.bytes().await else {
        return crate::ir::Prepared::default();
    };
    let Some(ctx) = crate::ir::decode_context(&bytes) else {
        return crate::ir::Prepared::default();
    };
    let text = crate::ir::render_context(
        &ctx,
        node_id,
        channel,
        model,
        crate::ir::small_budget(ctx.char_budget),
    );
    let spans = ctx
        .code_slices
        .iter()
        .map(|slice| crate::ir::CachedSpan {
            path: slice.path.clone(),
            start_line: slice.start_line,
            end_line: slice.end_line,
            text: String::from_utf8_lossy(&slice.raw_utf8).into_owned(),
        })
        .collect();
    crate::ir::Prepared {
        text,
        binary: bytes.to_vec(),
        spans,
        tree_oid: String::new(),
    }
}

async fn load_agenda(cfg: &AppConfig) -> Option<String> {
    let url = cfg.calendar.ics_url.trim();
    if url.is_empty() {
        return None;
    }
    let client = hub_client(cfg, 8);
    let mut req = client.get(url);
    if !cfg.calendar.token_env.trim().is_empty() {
        if let Ok(token) = std::env::var(cfg.calendar.token_env.trim()) {
            if !token.trim().is_empty() {
                req = req.bearer_auth(token.trim());
            }
        }
    }
    let body = req.send().await.ok()?.text().await.ok()?;
    let now = now_ms();
    let horizon = 7 * 24 * 60 * 60 * 1000;
    Some(crate::calendar::format_agenda(&crate::calendar::upcoming(
        &body, now, horizon,
    )))
}

async fn collect_channel_entries(
    st: &WebState,
    channel: &str,
) -> (Vec<ContextEntry>, Option<std::path::PathBuf>) {
    pull_remote_entries(st, channel).await;
    let channel_row = st.db.get_channel(channel).await.ok().flatten();
    let namespaces = channel_row
        .as_ref()
        .map(|c| c.context_namespaces.clone())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![channel.to_string()]);
    let mut merged: HashMap<String, ContextEntry> = HashMap::new();
    let is_pub = channel_is_public(st, channel).await;
    let mut outline_dir = None;
    if !public_skips_checkout(&st.cfg, channel, is_pub) {
        outline_dir = project_dir(&st.cfg, channel);
    }
    for ns in &namespaces {
        if let Ok(entries) = st.db.load_entries(Some(ns)).await {
            for e in entries {
                merged.insert(e.id.clone(), e);
            }
        }
        if is_pub {
            if let Some(url) = master_url(&st.cfg) {
                if let Ok(env) = hub::query_namespace(url, ns).await {
                    for e in env.entries {
                        merged.entry(e.id.clone()).or_insert(e);
                    }
                }
            }
        }
        if !public_skips_checkout(&st.cfg, ns, is_pub) {
            if outline_dir.is_none() {
                outline_dir = project_dir(&st.cfg, ns);
            }
            if let Some(dir) = project_dir(&st.cfg, ns) {
                let origin = st.cfg.node.id.clone();
                let ns = ns.clone();
                if let Ok(Ok(files)) =
                    tokio::task::spawn_blocking(move || scan_workdir(&dir, &ns, &origin)).await
                {
                    for e in files {
                        merged.entry(e.id.clone()).or_insert(e);
                    }
                }
            }
        }
        if let Some(repo) = st.cfg.git.watched_repos.iter().find(|r| &r.namespace == ns) {
            let path = repo.local_path.clone();
            let ns = ns.clone();
            let origin = st.cfg.node.id.clone();
            if let Ok(Ok(files)) =
                tokio::task::spawn_blocking(move || scan_workdir(Path::new(&path), &ns, &origin))
                    .await
            {
                for e in files {
                    merged.entry(e.id.clone()).or_insert(e);
                }
            }
        }
    }
    (merged.into_values().collect(), outline_dir)
}

fn repo_read(entries: &[ContextEntry], channel: &str, spec: &str) -> String {
    let (req_path, range) = match crate::browse::parse_read_spec(spec) {
        Ok(parsed) => parsed,
        Err(err) => return err.to_string(),
    };
    let needle = req_path.to_ascii_lowercase();
    let exact: Vec<_> = entries
        .iter()
        .filter(|e| e.source_path.eq_ignore_ascii_case(&req_path))
        .collect();
    let found: Vec<_> = if !exact.is_empty() {
        exact
    } else {
        entries
            .iter()
            .filter(|e| {
                let p = e.source_path.to_ascii_lowercase();
                p.ends_with(&format!("/{needle}")) || p == needle
            })
            .collect()
    };
    match found.as_slice() {
        [e] => {
            let body = crate::browse::format_line_slice(&e.content, range, 7_000);
            format!("### [CODE: {} @ {}]\n{body}", e.source_path, e.origin_node)
        }
        [] => format!("File `{req_path}` not found in channel `{channel}`."),
        many => {
            let names: Vec<_> = many
                .iter()
                .take(8)
                .map(|e| e.source_path.as_str())
                .collect();
            format!(
                "File `{req_path}` is ambiguous. Use a full path: {}",
                names.join(", ")
            )
        }
    }
}

fn repo_grep(entries: &[ContextEntry], channel: &str, pattern: &str) -> String {
    let needle = pattern.trim();
    if needle.is_empty() {
        return "empty search pattern".into();
    }
    let needle_low = needle.to_ascii_lowercase();
    let mut hits = Vec::new();
    for e in entries {
        if e.entry_type != EntryType::Dynamic as i32 || e.source_path.starts_with("@diff:") {
            continue;
        }
        for (idx, line) in e.content.lines().enumerate() {
            if line.to_ascii_lowercase().contains(&needle_low) {
                hits.push(format!("{}:{:>5}|{}", e.source_path, idx + 1, line.trim()));
                if hits.len() >= 40 {
                    break;
                }
            }
        }
        if hits.len() >= 40 {
            break;
        }
    }
    if hits.is_empty() {
        format!("No matches for `{needle}` in channel `{channel}`.")
    } else {
        hits.join("\n")
    }
}

fn number_harvest_code(text: &str) -> String {
    let mut out = String::new();
    let mut numbering = false;
    let mut n = 0usize;
    for line in text.lines() {
        if line.starts_with("### ") {
            numbering = line.starts_with("### [CODE:");
            n = 0;
            out.push_str(line);
            out.push('\n');
            continue;
        }
        if numbering {
            n += 1;
            out.push_str(&format!("{n:>5}|{line}\n"));
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

async fn project_outline(cfg: &AppConfig, dir: std::path::PathBuf) -> String {
    if !cfg.git.harvest_command.is_empty() {
        let program = cfg.git.harvest_command[0].clone();
        let args: Vec<String> = cfg.git.harvest_command[1..].to_vec();
        let path = dir.clone();
        let harvested = tokio::process::Command::new(&program)
            .args(&args)
            .arg(&path)
            .output();
        if let Ok(Ok(out)) =
            tokio::time::timeout(std::time::Duration::from_secs(20), harvested).await
        {
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if !text.is_empty() {
                    let numbered = number_harvest_code(&text);
                    return numbered.chars().take(28_000).collect();
                }
            }
        }
    }
    tokio::task::spawn_blocking(move || crate::git_sync::project_outline(&dir))
        .await
        .ok()
        .and_then(|r| r.ok())
        .unwrap_or_default()
}

async fn store_message(
    st: &WebState,
    msg: SessionMessage,
    sync_hub: bool,
    detail: &str,
) -> SessionMessage {
    let stored = if sync_hub {
        if let Some(url) = master_url(&st.cfg) {
            match hub::append_public(url, msg.clone(), &st.cfg.node.id, st.node_key.as_ref()).await
            {
                Ok(stored) => {
                    let _ = st.db.append_message(&stored).await;
                    stored
                }
                Err(err) => {
                    warn!("hub append failed, keeping the message locally: {err}");
                    if let Some(stored) = http_append(st, &msg).await {
                        let _ = st.db.append_message(&stored).await;
                        stored
                    } else {
                        local_append(st, msg).await
                    }
                }
            }
        } else if let Ok(stored) = st.db.append_public_message(&msg).await {
            let action = if crate::models::is_human_role(&stored.author) {
                "chat.request"
            } else {
                "chat.reply"
            };
            let _ = st
                .db
                .record_audit(
                    &st.cfg.node.id,
                    action,
                    &stored.channel_id,
                    &stored.thread_id,
                    &stored.content,
                )
                .await;
            stored
        } else {
            local_append(st, msg).await
        }
    } else {
        local_append(st, msg).await
    };
    let viewing = st
        .presence
        .lock()
        .ok()
        .map(|p| p.viewing && p.channel == stored.channel_id)
        .unwrap_or(false);
    if crate::models::is_human_role(&stored.author) || viewing {
        let _ = st.db.mark_read(&stored.channel_id, stored.seq as i64).await;
    }
    if !detail.is_empty() {
        let _ = st
            .db
            .save_message_detail(&stored.channel_id, &stored.thread_id, stored.seq, detail)
            .await;
    }
    if let Ok(Some(link)) = st.db.get_p2p(&stored.channel_id).await {
        push_one(&link, &stored, false, 0).await;
    }
    st.events.emit(
        "message.created",
        serde_json::json!({
            "channel": stored.channel_id,
            "thread": stored.thread_id,
            "seq": stored.seq,
            "author": stored.author,
            "trust_tier": crate::roles::trust_tier(&stored.channel_id),
        }),
    );
    stored
}

async fn local_append(st: &WebState, mut msg: SessionMessage) -> SessionMessage {
    if msg.seq == 0 {
        msg.seq = st
            .db
            .next_seq(&msg.channel_id, &msg.thread_id)
            .await
            .unwrap_or(1);
    }
    let _ = st.db.append_message(&msg).await;
    msg
}

fn project_dir(cfg: &AppConfig, ns: &str) -> Option<std::path::PathBuf> {
    let name = ns.strip_prefix("local/").unwrap_or(ns);
    cfg.git.project_roots.iter().find_map(|root| {
        let path = std::path::PathBuf::from(&root.path).join(name);
        path.is_dir().then_some(path)
    })
}

/// A public channel tracks the hub copy. A private checkout of that same
/// directory belongs to `local/<name>`, so it is not mixed into the public one.
fn public_skips_checkout(cfg: &AppConfig, ns: &str, public: bool) -> bool {
    if !public || ns.starts_with("local/") {
        return false;
    }
    cfg.git.project_roots.iter().any(|root| {
        crate::storage::normalize_visibility(&root.visibility).unwrap_or("private") == "private"
            && std::path::Path::new(&root.path).join(ns).is_dir()
    })
}

#[derive(Deserialize)]
struct CompleteReq {
    #[serde(default)]
    model: String,
    #[serde(default)]
    system: String,
    #[serde(default)]
    turns: Vec<ChatTurn>,
    #[serde(default)]
    audit: Option<AuditHint>,
    /// Caller config, underneath this daemon's provider sampling.
    #[serde(default)]
    sampling: crate::config::Sampling,
    /// Checkbox and other fields that win over the provider.
    #[serde(default)]
    sampling_ui: crate::config::Sampling,
}

#[derive(Clone, Deserialize)]
struct AuditHint {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

async fn handle_complete(
    State(st): State<Arc<WebState>>,
    Json(req): Json<CompleteReq>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    if let Some(hint) = req.audit.clone() {
        let preview = req
            .turns
            .iter()
            .rev()
            .find(|t| t.role == "user")
            .map(|t| t.text.chars().take(400).collect::<String>())
            .unwrap_or_default();
        let detail = serde_json::json!({
            "model": req.model,
            "preview": preview
        })
        .to_string();
        let _ = st
            .db
            .record_audit(
                if hint.node_id.is_empty() {
                    &st.cfg.node.id
                } else {
                    &hint.node_id
                },
                "model.request",
                &hint.channel,
                &hint.thread,
                &detail,
            )
            .await;
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<StreamEvent>(64);
    let channel = req
        .audit
        .as_ref()
        .map(|hint| hint.channel.clone())
        .unwrap_or_default();
    let thread = req
        .audit
        .as_ref()
        .map(|hint| hint.thread.clone())
        .unwrap_or_default();
    tokio::spawn(async move {
        if let Err(err) = route_stream(
            &st,
            &req.model,
            &req.system,
            &req.turns,
            tx.clone(),
            None,
            req.sampling,
            req.sampling_ui,
        )
        .await
        {
            warn!(
                model = %req.model,
                channel = %channel,
                thread = %thread,
                error = %err,
                "internal complete failed"
            );
            let _ = tx
                .send(StreamEvent::Delta {
                    text: format!("[ERROR] {err}"),
                    model: String::new(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Done {
                    model_used: req.model.clone(),
                    model: req.model.clone(),
                    failed: true,
                })
                .await;
        }
    });
    let stream = ReceiverStream::new(rx)
        .map(|ev| Ok(Event::default().data(serde_json::to_string(&ev).unwrap_or_default())));
    Sse::new(stream).keep_alive(KeepAlive::default())
}

fn sampling_layers(
    cfg: &AppConfig,
    model: &str,
    think: Option<bool>,
    effort: Option<&str>,
    allow_tools: Option<bool>,
) -> (crate::config::Sampling, crate::config::Sampling) {
    let under = cfg
        .models
        .sampling
        .clone()
        .overlay(crate::models::sampling_for_model(
            &cfg.models.model_sampling,
            model,
        ));
    let mut over = crate::config::Sampling::default();
    over.think = think;
    over.reasoning_effort = effort.and_then(crate::config::ReasoningEffort::parse);
    over.allow_tools = allow_tools;
    (under, over)
}

async fn route_base(st: &WebState, model: &str) -> Option<String> {
    if let Some(base) = export_base(st, model) {
        return Some(base);
    }
    if st.models.can_serve(model).await {
        return None;
    }
    if let Some(base) = master_http(&st.cfg) {
        return Some(base.to_string());
    }
    None
}

fn export_base(st: &WebState, model: &str) -> Option<String> {
    let now = now_ms();
    let node = {
        let guard = st.loads.lock().ok()?;
        guard.values().find_map(|host| {
            let fresh = now.saturating_sub(host.updated_ms) < crate::journal::FRESH_MS;
            (fresh && host.node != st.cfg.node.id && host.exported.iter().any(|id| id == model))
                .then(|| host.node.clone())
        })
    }?;
    neighbor_base(st, &node)
}

async fn route_stream(
    st: &WebState,
    model: &str,
    system: &str,
    turns: &[ChatTurn],
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
    audit: Option<serde_json::Value>,
    under: crate::config::Sampling,
    over: crate::config::Sampling,
) -> anyhow::Result<(String, String)> {
    if let Some(base) = route_base(st, model).await {
        return relay_complete(&base, model, system, turns, tx, audit, under, over).await;
    }
    st.models
        .stream_chat(model, system, turns, under, over, tx)
        .await
}

async fn dispatch_chat(
    st: &WebState,
    model: &str,
    system: &str,
    turns: &[ChatTurn],
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
    audit: Option<serde_json::Value>,
    think: Option<bool>,
    effort: Option<&str>,
    allow_tools: Option<bool>,
    session: &crate::tools::SessionTools,
) -> anyhow::Result<(String, String)> {
    let (under, mut over) = sampling_layers(&st.cfg, model, think, effort, allow_tools);
    over.session_tools = Some(crate::tools::openai_tools_for(session));
    route_stream(st, model, system, turns, tx, audit, under, over).await
}

async fn relay_complete(
    base: &str,
    model: &str,
    system: &str,
    turns: &[ChatTurn],
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
    audit: Option<serde_json::Value>,
    sampling: crate::config::Sampling,
    sampling_ui: crate::config::Sampling,
) -> anyhow::Result<(String, String)> {
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .build()?;
    let url = format!("{}/api/internal/complete", base.trim_end_matches('/'));
    let mut resp = client
        .post(url)
        .json(&serde_json::json!({
            "model": model,
            "system": system,
            "turns": turns,
            "audit": audit,
            "sampling": sampling,
            "sampling_ui": sampling_ui
        }))
        .send()
        .await?;
    if !resp.status().is_success() {
        warn!(model, status = %resp.status(), "model relay rejected");
        anyhow::bail!("hub model route status {}", resp.status());
    }
    let mut carry = Vec::new();
    let mut text = String::new();
    let mut used = String::new();
    let mut failed = false;
    let idle = std::time::Duration::from_secs(300);
    loop {
        let chunk = match tokio::time::timeout(idle, resp.chunk()).await {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(err)) => {
                warn!(model, error = %err, "model relay read failed");
                anyhow::bail!("{err}")
            }
            Err(_) => {
                warn!(model, idle_s = idle.as_secs(), "model relay went quiet");
                anyhow::bail!("hub model route went quiet for {}s", idle.as_secs())
            }
        };
        let Some(chunk) = chunk else {
            break;
        };
        carry.extend_from_slice(&chunk);
        while let Some(pos) = carry.iter().position(|b| *b == b'\n') {
            let raw: Vec<u8> = carry.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let Ok(ev) = serde_json::from_str::<StreamEvent>(data.trim()) else {
                continue;
            };
            match &ev {
                StreamEvent::Delta { text: delta, .. } => text.push_str(delta),
                StreamEvent::Done {
                    model_used,
                    failed: flag,
                    ..
                } => {
                    failed = *flag || model_used == "error";
                    used = stored_model(model, model_used);
                }
                _ => {}
            }
            let _ = tx.send(stamp(ev, model)).await;
        }
    }
    if used.is_empty() {
        used = model.to_string();
    }
    if failed {
        let detail = text.trim().trim_start_matches("[ERROR]").trim().to_string();
        let detail = if detail.is_empty() {
            "model call failed".to_string()
        } else {
            detail
        };
        warn!(model, error = %detail, "model relay reported failure");
        anyhow::bail!(detail);
    }
    Ok((text, used))
}

/// A failed call is still that model's reply. `error` is not an author.
fn stored_model(requested: &str, reported: &str) -> String {
    if reported.is_empty() || reported == "error" {
        requested.to_string()
    } else if reported.starts_with("hermes/")
        && requested.contains('/')
        && !requested.starts_with("hermes/")
    {
        // The node used to report the provider id. The catalog id keeps the node.
        requested.to_string()
    } else {
        reported.to_string()
    }
}

async fn wait_for_calls(
    slot: &Mutex<Vec<crate::tools::ToolCall>>,
    reply: &str,
) -> Vec<crate::tools::ToolCall> {
    for _ in 0..40 {
        let calls = slot
            .lock()
            .ok()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        if !reply.trim().is_empty() || !calls.is_empty() {
            return calls;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    slot.lock()
        .ok()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn push_cap(buf: &mut String, piece: &str) {
    buf.push_str(piece);
    const CAP: usize = 24_000;
    if buf.len() > CAP {
        let drop = buf.len() - CAP;
        let mut cut = drop;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

fn push_thought(buf: &mut String, piece: &str) {
    buf.push_str(piece);
    const CAP: usize = 64_000;
    if buf.len() > CAP {
        let drop = buf.len() - CAP;
        let mut cut = drop;
        while cut < buf.len() && !buf.is_char_boundary(cut) {
            cut += 1;
        }
        buf.drain(..cut);
    }
}

struct StopFacts<'a> {
    model: &'a str,
    failed: bool,
    cancelled: bool,
    lookup_stopped: bool,
    tool_rounds: u32,
    visible: &'a str,
    thought: &'a str,
    error: &'a str,
    lookups: &'a str,
    duration_ms: i64,
    idle_timeout_s: u64,
    prompt_tokens: u32,
    completion_tokens: u32,
}

fn thought_tail(thought: &str) -> String {
    let trimmed = thought.trim();
    let count = trimmed.chars().count();
    trimmed.chars().skip(count.saturating_sub(80)).collect()
}

fn reply_stop(facts: &StopFacts<'_>) -> serde_json::Value {
    let visible_chars = facts.visible.trim().chars().count();
    let thought_chars = facts.thought.trim().chars().count();
    let trace = tool_trace(facts.lookups);
    let trace_only = !trace.is_empty()
        && (facts.visible.trim().is_empty()
            || facts.visible.trim() == trace.trim()
            || facts.visible.trim().starts_with(trace.trim())
                && !facts.visible.contains("```diff")
                && crate::browse::take_requests(facts.visible).0.trim() == trace.trim());
    let timed_out = facts.error.contains("timed out")
        || facts.error.contains("went quiet")
        || facts.error.contains("timeout");
    let empty = facts.error.contains("empty reply")
        || facts.error.contains("no visible text")
        || (facts.failed && visible_chars == 0);
    let reason = if facts.cancelled {
        "cancelled"
    } else if timed_out {
        "idle_timeout"
    } else if empty {
        "empty_visible"
    } else if facts.failed {
        "provider_error"
    } else if facts.lookup_stopped {
        "lookup_cap"
    } else if trace_only {
        "tool_trace_only"
    } else {
        "finished"
    };
    let mut detail = match reason {
        "cancelled" => format!(
            "{} was cancelled after {} ms. Visible chars {}, thought chars {}.",
            facts.model, facts.duration_ms, visible_chars, thought_chars
        ),
        "idle_timeout" => format!(
            "{} stopped because the stream went quiet. Idle timeout is {}s. Duration {} ms. Visible chars {}, thought chars {}. Provider error: {}",
            facts.model,
            facts.idle_timeout_s,
            facts.duration_ms,
            visible_chars,
            thought_chars,
            facts.error
        ),
        "empty_visible" => format!(
            "{} finished with no visible text after {} ms. Thought chars {}. The call was not cancelled. Idle timeout is {}s and the duration shows whether that timer fired. Prompt tokens {}, completion tokens {}. Thought ended with: {}",
            facts.model,
            facts.duration_ms,
            thought_chars,
            facts.idle_timeout_s,
            facts.prompt_tokens,
            facts.completion_tokens,
            thought_tail(facts.thought)
        ),
        "provider_error" => format!(
            "{} failed after {} ms. Visible chars {}, thought chars {}. {}",
            facts.model, facts.duration_ms, visible_chars, thought_chars, facts.error
        ),
        "lookup_cap" => format!(
            "{} hit the lookup round cap after {} tool rounds. Stored text is the lookup trace. Duration {} ms.",
            facts.model, facts.tool_rounds, facts.duration_ms
        ),
        "tool_trace_only" => format!(
            "{} stopped after {} tool rounds with no finished answer. Stored text is only the tool trace. Duration {} ms. Thought chars {}. Lookups: {}",
            facts.model,
            facts.tool_rounds,
            facts.duration_ms,
            thought_chars,
            facts.lookups.chars().take(400).collect::<String>()
        ),
        _ => format!(
            "{} finished after {} ms. Visible chars {}, thought chars {}, tool rounds {}.",
            facts.model, facts.duration_ms, visible_chars, thought_chars, facts.tool_rounds
        ),
    };
    if !facts.error.is_empty() && reason != "provider_error" && reason != "idle_timeout" {
        detail.push_str(" Provider error: ");
        detail.push_str(facts.error);
    }
    serde_json::json!({
        "reason": reason,
        "detail": detail,
        "visible_chars": visible_chars,
        "thought_chars": thought_chars,
        "tool_rounds": facts.tool_rounds,
        "duration_ms": facts.duration_ms,
        "idle_timeout_s": facts.idle_timeout_s,
        "cancelled": facts.cancelled,
        "prompt_tokens": facts.prompt_tokens,
        "completion_tokens": facts.completion_tokens,
        "thought_tail": thought_tail(facts.thought),
    })
}

fn stored_thought(streamed: &str, captured: &str) -> String {
    let (_, from_text) = crate::roles::take_think(streamed);
    let mut thought = captured.trim().to_string();
    if thought.is_empty() {
        thought = from_text;
    } else if !from_text.trim().is_empty() && !thought.contains(from_text.trim()) {
        thought.push('\n');
        thought.push_str(from_text.trim());
    }
    thought
}

fn latest_reply<'a>(rows: &'a [SessionMessage], model: &str) -> Option<&'a SessionMessage> {
    rows.iter().rev().find(|row| {
        row.author == model
            || (model.ends_with("/hermes-agent") && row.author == "hermes/hermes-agent")
    })
}

fn note_turn(
    st: &WebState,
    channel: &str,
    thread: &str,
    model: &str,
    role: &str,
    round: u32,
    max_rounds: u32,
    turn: u32,
    effort: &str,
) {
    let now = now_ms();
    st.pulse.touch(channel, thread, |pulse| {
        if pulse.debate_started_ms == 0 {
            pulse.debate_started_ms = now;
        }
        pulse.awaiting = true;
        pulse.model = model.to_string();
        pulse.role = role.to_string();
        pulse.stage = "THINKING".into();
        pulse.round = round;
        pulse.max_rounds = max_rounds;
        pulse.turn = turn;
        pulse.turn_started_ms = now;
        pulse.thought.clear();
        pulse.text.clear();
        pulse.think_tokens = 0;
        pulse.out_tokens = 0;
        if !effort.is_empty() {
            pulse.effort = effort.to_string();
        }
        pulse.updated_ms = now;
    });
    set_live(st, channel, "reply", now + 20_000);
}

async fn fetch_backend_status(st: &WebState, model: &str) -> Option<crate::pulse::BackendStatus> {
    if let Some(status) = fetch_local_backend_status(st, model).await {
        return Some(status);
    }
    let base = export_base(st, model)?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .ok()?;
    let url = format!(
        "{}/api/internal/backend-status?model={}&local=1",
        base.trim_end_matches('/'),
        urlencoding_lite(model)
    );
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value = resp.json::<serde_json::Value>().await.ok()?;
    Some(crate::pulse::parse_backend_status(&value))
}

async fn fetch_local_backend_status(
    st: &WebState,
    model: &str,
) -> Option<crate::pulse::BackendStatus> {
    let (base, _, path) = st.models.provider_endpoint(model).await?;
    if path.trim().is_empty() {
        return None;
    }
    let trimmed = base.trim().trim_end_matches('/');
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
    let url = if path.starts_with('/') {
        format!("{root}{path}")
    } else {
        format!("{root}/{path}")
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let value = resp.json::<serde_json::Value>().await.ok()?;
    Some(crate::pulse::parse_backend_status(&value))
}

fn spawn_status_poll(
    st: Arc<WebState>,
    model: String,
    channel: String,
    thread: String,
    stop: Arc<std::sync::atomic::AtomicBool>,
) -> Option<tokio::task::JoinHandle<()>> {
    Some(tokio::spawn(async move {
        loop {
            if let Some(status) = fetch_backend_status(&st, &model).await {
                if let Some(window) = status.max_seq.or(status.window) {
                    st.models.note_status_window(&model, window);
                }
                st.pulse.touch(&channel, &thread, |pulse| {
                    crate::pulse::apply_backend(pulse, &status);
                    pulse.updated_ms = now_ms();
                });
            }
            if stop.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }))
}

async fn chat_window(st: &WebState, model: &str) -> (u32, Option<u32>, Option<u32>) {
    let sampling = st
        .cfg
        .models
        .sampling
        .clone()
        .overlay(crate::models::sampling_for_model(
            &st.cfg.models.model_sampling,
            model,
        ));
    let from_models = st
        .models
        .discovered_window(model)
        .await
        .or_else(|| exported_window(st, model));
    let discovered = if from_models.is_some() {
        from_models
    } else if sampling.num_ctx.unwrap_or(0) > 0 {
        None
    } else {
        let mut seq = st.models.status_window(model);
        if seq.is_none() {
            if let Some(status) = fetch_backend_status(st, model).await {
                seq = status.max_seq.or(status.window);
                if let Some(window) = seq {
                    st.models.note_status_window(model, window);
                }
            }
        }
        seq
    };
    let window = crate::tools::effective_window(model, sampling.num_ctx, discovered);
    (window, sampling.num_ctx, sampling.max_tokens)
}

async fn note_prompt(
    st: &WebState,
    channel: &str,
    thread: &str,
    model: &str,
    ctx: &str,
    turns: &[ChatTurn],
    effort: &str,
    round: u32,
    role: &str,
) {
    let sys = crate::pulse::estimate_tokens(ctx);
    let last = turns
        .last()
        .map(|turn| crate::pulse::estimate_tokens(&turn.text))
        .unwrap_or(0);
    let history = turns
        .iter()
        .rev()
        .skip(1)
        .map(|turn| crate::pulse::estimate_tokens(&turn.text))
        .sum::<u32>();
    let (window, _, _) = chat_window(st, model).await;
    let now = now_ms();
    st.pulse.touch(channel, thread, |pulse| {
        let previous = pulse.history_tokens;
        if previous > history && history > 0 {
            pulse.compactions = pulse.compactions.saturating_add(1);
            pulse.compacted_tokens = pulse
                .compacted_tokens
                .saturating_add(previous.saturating_sub(history));
        }
        pulse.awaiting = true;
        pulse.model = model.to_string();
        if !role.is_empty() {
            pulse.role = role.to_string();
        }
        if pulse.stage.is_empty() {
            pulse.stage = "THINKING".into();
        }
        if round > 0 {
            pulse.round = round;
        }
        if pulse.turn_started_ms == 0 {
            pulse.turn_started_ms = now;
        }
        if pulse.debate_started_ms == 0 {
            pulse.debate_started_ms = now;
        }
        pulse.sys_tokens = sys;
        pulse.history_tokens = history;
        pulse.last_tokens = last;
        pulse.window_tokens = window;
        if !effort.is_empty() {
            pulse.effort = effort.to_string();
        }
        pulse.updated_ms = now;
    });
}

#[derive(Deserialize)]
struct PulseQuery {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

async fn handle_hardware(State(st): State<Arc<WebState>>) -> Json<crate::pulse::Hardware> {
    Json(st.pulse.hardware())
}

fn stored_coordinator(st: &WebState) -> String {
    st.coordinator_id
        .lock()
        .ok()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

fn set_coordinator(st: &WebState, id: &str) {
    if let Ok(mut guard) = st.coordinator_id.lock() {
        *guard = id.to_string();
    }
}

async fn resolved_coordinator(st: &WebState) -> String {
    refresh_coordinator(st).await;
    let current = stored_coordinator(st);
    if !current.is_empty() {
        return current;
    }
    if matches!(st.cfg.node.mode, NodeMode::Master) {
        st.cfg.node.id.clone()
    } else {
        String::new()
    }
}

async fn refresh_coordinator(st: &WebState) {
    if matches!(st.cfg.node.mode, NodeMode::Master) {
        if stored_coordinator(st).is_empty() {
            set_coordinator(st, &st.cfg.node.id);
        }
        return;
    }
    let Some(base) = master_http(&st.cfg) else {
        if stored_coordinator(st).is_empty() {
            set_coordinator(st, &st.cfg.node.id);
        }
        return;
    };
    let client = hub_client(&st.cfg, 4);
    let url = format!("{}/api/config", base.trim_end_matches('/'));
    if let Ok(resp) = client.get(url).send().await {
        if let Ok(body) = resp.json::<serde_json::Value>().await {
            if let Some(id) = body.get("coordinator").and_then(|v| v.as_str()) {
                if !id.is_empty() {
                    set_coordinator(st, id);
                }
            }
            if let Some(epoch) = body.get("coordinator_epoch").and_then(|v| v.as_u64()) {
                st.coordinator_epoch.store(epoch, Ordering::Relaxed);
            }
        }
    }
}

async fn coordinator_priority_of(st: &WebState) -> u8 {
    let id = resolved_coordinator(st).await;
    if id == st.cfg.node.id {
        return st.cfg.node.coordinator_priority();
    }
    if let Ok(guard) = st.loads.lock() {
        if let Some(host) = guard.get(&id) {
            return host.coordinator_priority;
        }
    }
    0
}

async fn coordinator_http(st: &WebState, coordinator: &str) -> Option<String> {
    if coordinator.is_empty() || coordinator == st.cfg.node.id {
        return None;
    }
    if let Some(base) = neighbor_base(st, coordinator) {
        return Some(base);
    }
    master_http(&st.cfg).map(str::to_string)
}

async fn coordinator_hardware(st: &WebState, coordinator: &str) -> crate::pulse::Hardware {
    if coordinator.is_empty() || coordinator == st.cfg.node.id {
        return st.pulse.hardware();
    }
    if let Some(base) = coordinator_http(st, coordinator).await {
        let client = hub_client(&st.cfg, 4);
        let url = format!("{}/api/hardware", base.trim_end_matches('/'));
        if let Ok(resp) = client.get(url).send().await {
            if let Ok(sample) = resp.json::<crate::pulse::Hardware>().await {
                return sample;
            }
        }
    }
    crate::pulse::Hardware::default()
}

fn coordinator_load(st: &WebState, coordinator: &str) -> serde_json::Value {
    if let Ok(guard) = st.loads.lock() {
        if let Some(host) = guard.get(coordinator) {
            return serde_json::json!({
                "inflight": host.inflight,
                "capacity": host.capacity,
                "stalled": host.stalled,
                "suspended": host.suspended,
            });
        }
    }
    if coordinator == st.cfg.node.id {
        return serde_json::json!({
            "inflight": st.local_inflight.load(Ordering::Relaxed),
            "capacity": st.cfg.models.max_inflight.max(1),
            "stalled": false,
            "suspended": st.suspended.load(Ordering::Relaxed),
        });
    }
    serde_json::json!({})
}

async fn handle_pulse(
    State(st): State<Arc<WebState>>,
    Query(q): Query<PulseQuery>,
) -> Json<serde_json::Value> {
    let thread = if q.thread.is_empty() {
        "main"
    } else {
        q.thread.as_str()
    };
    let coordinator = resolved_coordinator(&st).await;
    if !q.channel.is_empty() {
        let visibility = channel_visibility(&st, &q.channel).await;
        let public = visibility == "public" || visibility == "shared";
        if public {
            if let Some(base) = coordinator_http(&st, &coordinator).await {
                let client = hub_client(&st.cfg, 4);
                let url = format!(
                    "{}/api/pulse?channel={}&thread={}",
                    base.trim_end_matches('/'),
                    urlencoding_lite(&q.channel),
                    urlencoding_lite(thread)
                );
                if let Ok(resp) = client.get(url).send().await {
                    if let Ok(body) = resp.json::<serde_json::Value>().await {
                        return Json(body);
                    }
                }
            }
        }
    }
    let mut chat = if q.channel.is_empty() {
        None
    } else {
        st.pulse.get(&q.channel, thread)
    };
    if let Some(pulse) = chat.as_mut() {
        let now = now_ms();
        if pulse.awaiting && pulse.turn_started_ms > 0 && pulse.gen_tps == 0.0 {
            let elapsed = now.saturating_sub(pulse.turn_started_ms).max(1) as u64 * 1_000_000;
            let produced = pulse.think_tokens.saturating_add(pulse.out_tokens);
            if produced > 0 {
                pulse.gen_tps = crate::pulse::tokens_per_sec(produced, elapsed);
            }
        }
        if pulse.prefill_tps == 0.0
            && pulse.sys_tokens > 0
            && pulse.turn_started_ms > 0
            && !pulse.thought.is_empty()
        {
            let first = pulse
                .updated_ms
                .saturating_sub(pulse.turn_started_ms)
                .max(1) as u64
                * 1_000_000;
            pulse.prefill_tps = crate::pulse::tokens_per_sec(pulse.used_tokens(), first);
        }
    }
    let model = chat
        .as_ref()
        .map(|pulse| pulse.model.clone())
        .unwrap_or_default();
    let hardware = hardware_for(&st, &model).await;
    let used = chat.as_ref().map(|pulse| pulse.used_tokens()).unwrap_or(0);
    let window = chat.as_ref().map(|pulse| pulse.window_tokens).unwrap_or(0);
    let pct = crate::pulse::fill_pct(used, window);
    Json(serde_json::json!({
        "chat": chat,
        "used_tokens": used,
        "fill_pct": pct,
        "fill_tone": crate::pulse::fill_tone(pct),
        "hardware": hardware,
        "coordinator": coordinator,
        "coordinator_priority": coordinator_priority_of(&st).await,
        "coordinator_epoch": st.coordinator_epoch.load(Ordering::Relaxed),
        "coordinator_hardware": coordinator_hardware(&st, &coordinator).await,
        "coordinator_load": coordinator_load(&st, &coordinator),
        "now_ms": now_ms(),
    }))
}

fn urlencoding_lite(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

#[derive(Deserialize)]
struct SnapshotQuery {
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

async fn context_snapshot(st: &WebState, channel: &str, thread: &str) -> serde_json::Value {
    let channels = st
        .db
        .channels_visible_to(&st.cfg.node.id)
        .await
        .unwrap_or_default();
    let public: Vec<String> = channels
        .iter()
        .filter(|row| row.visibility == "public" || row.visibility == "shared")
        .map(|row| row.name.clone())
        .collect();
    let mut messages = 0usize;
    if !channel.is_empty() {
        let thread = if thread.is_empty() { "main" } else { thread };
        messages = st
            .db
            .load_shown(channel, thread, 500)
            .await
            .map(|rows| rows.len())
            .unwrap_or(0);
    }
    serde_json::json!({
        "node": st.cfg.node.id,
        "coordinator": stored_coordinator(st),
        "channels": public.len(),
        "public": public,
        "channel": channel,
        "thread": thread,
        "messages": messages,
    })
}

async fn handle_context_snapshot(
    State(st): State<Arc<WebState>>,
    Query(q): Query<SnapshotQuery>,
) -> Json<serde_json::Value> {
    Json(context_snapshot(&st, &q.channel, &q.thread).await)
}

#[derive(Deserialize)]
struct TransitReq {
    to: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
}

async fn fetch_snapshot(
    st: &WebState,
    node: &str,
    channel: &str,
    thread: &str,
) -> Option<serde_json::Value> {
    let base = if node == st.cfg.node.id {
        return Some(context_snapshot(st, channel, thread).await);
    } else {
        coordinator_http(st, node).await?
    };
    let client = hub_client(&st.cfg, 6);
    let url = format!(
        "{}/api/internal/context-snapshot?channel={}&thread={}",
        base.trim_end_matches('/'),
        urlencoding_lite(channel),
        urlencoding_lite(thread)
    );
    let resp = client.get(url).send().await.ok()?;
    resp.json().await.ok()
}

async fn handle_coordinator_transit(
    State(st): State<Arc<WebState>>,
    Json(req): Json<TransitReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let to = req.to.trim();
    if to.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if let Some(base) = master_http(&st.cfg) {
        let client = hub_client(&st.cfg, 12);
        let url = format!(
            "{}/api/internal/coordinator/transit",
            base.trim_end_matches('/')
        );
        let resp = client
            .post(url)
            .json(&serde_json::json!({
                "to": to,
                "from": req.from,
                "channel": req.channel,
                "thread": req.thread
            }))
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if !resp.status().is_success() {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let body = resp
            .json::<serde_json::Value>()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        if let Some(id) = body.get("coordinator").and_then(|v| v.as_str()) {
            set_coordinator(&st, id);
        }
        return Ok(Json(body));
    }
    if !matches!(st.cfg.node.mode, NodeMode::Master) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let current = resolved_coordinator(&st).await;
    let from = req.from.trim();
    let hub_before = context_snapshot(&st, &req.channel, &req.thread).await;
    let from_snap = if from.is_empty() {
        None
    } else {
        fetch_snapshot(&st, from, &req.channel, &req.thread).await
    };
    set_coordinator(&st, to);
    let epoch = now_ms() as u64;
    st.coordinator_epoch.store(epoch, Ordering::Relaxed);
    let _ = st.db.set_setting("active_coordinator", to).await;
    let hub_after = context_snapshot(&st, &req.channel, &req.thread).await;
    Ok(Json(serde_json::json!({
        "ok": true,
        "coordinator": to,
        "previous": current,
        "epoch": epoch,
        "from": from,
        "from_reachable": from_snap.is_some(),
        "from_snapshot": from_snap,
        "hub_before": hub_before,
        "hub_after": hub_after,
        "workers_untouched": true
    })))
}

async fn handle_events(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let last_id = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0);
    let replay = st.events.replay_after(last_id);
    let mut live = st.events.subscribe();
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        for frame in replay {
            if tx.send(Ok(event_frame(&frame))).await.is_err() {
                return;
            }
        }
        loop {
            match live.recv().await {
                Ok(frame) => {
                    if tx.send(Ok(event_frame(&frame))).await.is_err() {
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
    Sse::new(ReceiverStream::new(rx)).keep_alive(KeepAlive::default())
}

fn event_frame(frame: &crate::events::Frame) -> Event {
    Event::default()
        .id(frame.event_seq.to_string())
        .event(frame.kind.clone())
        .data(serde_json::to_string(frame).unwrap_or_else(|_| "{}".into()))
}

async fn hardware_for(st: &WebState, model: &str) -> crate::pulse::Hardware {
    if let Some(base) = export_base(st, model) {
        let client = hub_client(&st.cfg, 4);
        let url = format!("{}/api/hardware", base.trim_end_matches('/'));
        if let Ok(resp) = client.get(url).send().await {
            if let Ok(sample) = resp.json::<crate::pulse::Hardware>().await {
                return sample;
            }
        }
    }
    let host = model.split_once('/').map(|(host, _)| host).unwrap_or("");
    if !host.is_empty() && host != st.cfg.node.id {
        if let Some(base) = neighbor_base(st, host) {
            let client = hub_client(&st.cfg, 4);
            let url = format!("{}/api/hardware", base.trim_end_matches('/'));
            if let Ok(resp) = client.get(url).send().await {
                if let Ok(sample) = resp.json::<crate::pulse::Hardware>().await {
                    return sample;
                }
            }
        }
        if let Some(base) = master_http(&st.cfg) {
            let client = hub_client(&st.cfg, 4);
            let url = format!("{}/api/pulse?channel=&thread=", base.trim_end_matches('/'));
            if let Ok(resp) = client.get(url).send().await {
                if let Ok(body) = resp.json::<serde_json::Value>().await {
                    if let Ok(sample) = serde_json::from_value(body["hardware"].clone()) {
                        // Hub hardware is the hub machine. Prefer it only when the
                        // model host is the hub itself.
                        if host == "hub" || host == st.cfg.node.id {
                            return sample;
                        }
                    }
                }
            }
        }
    }
    st.pulse.hardware()
}

fn stamp(ev: StreamEvent, model: &str) -> StreamEvent {
    match ev {
        StreamEvent::Status { text, .. } => StreamEvent::Status {
            text,
            model: model.to_string(),
        },
        StreamEvent::Thought { text, .. } => StreamEvent::Thought {
            text,
            model: model.to_string(),
        },
        StreamEvent::Delta { text, .. } => StreamEvent::Delta {
            text,
            model: model.to_string(),
        },
        StreamEvent::Done {
            model_used, failed, ..
        } => StreamEvent::Done {
            model_used: stored_model(model, &model_used),
            model: model.to_string(),
            failed,
        },
        StreamEvent::Meter {
            prompt_tokens,
            completion_tokens,
            thought_tokens,
            cached_tokens,
            prompt_eval_ns,
            eval_ns,
            ..
        } => StreamEvent::Meter {
            prompt_tokens,
            completion_tokens,
            thought_tokens,
            cached_tokens,
            prompt_eval_ns,
            eval_ns,
            model: model.to_string(),
        },
        other => other,
    }
}

struct Tracked(Arc<WebState>);

impl Tracked {
    fn enter(st: Arc<WebState>) -> Self {
        st.local_inflight.fetch_add(1, Ordering::Relaxed);
        st.last_token_ms.store(now_ms(), Ordering::Relaxed);
        let publish = st.clone();
        tokio::spawn(async move {
            publish_load(&publish).await;
        });
        Self(st)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.0.local_inflight.fetch_sub(1, Ordering::Relaxed);
        let st = self.0.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                publish_load(&st).await;
            });
        }
    }
}

enum Round {
    Text(String, String),
    Cancelled,
    Failed(String),
}

enum PeerErr {
    Cancelled,
    Rejected(String),
    Unreachable,
}

fn neighbor_base(st: &WebState, node: &str) -> Option<String> {
    let guard = st.neighbors.lock().ok()?;
    guard
        .iter()
        .find(|n| n.name == node)
        .map(|n| n.base.clone())
}

fn board_weights(st: &WebState) -> Vec<crate::roles::RoleWeight> {
    let mut rows = published_roles(st);
    if let Ok(guard) = st.loads.lock() {
        for host in guard.values() {
            for role in &host.roles {
                if !rows
                    .iter()
                    .any(|have| have.node == role.node && have.role == role.role)
                {
                    rows.push(role.clone());
                }
            }
        }
    }
    rows
}

fn published_roles(st: &WebState) -> Vec<crate::roles::RoleWeight> {
    st.cfg
        .node
        .roles
        .iter()
        .filter(|row| crate::roles::parse_role(&row.role).is_some() && row.weight > 0)
        .map(|row| crate::roles::RoleWeight {
            node: st.cfg.node.id.clone(),
            role: row.role.clone(),
            weight: row.weight,
        })
        .collect()
}

fn touch_operator(st: &WebState) {
    st.last_operator_activity_ms
        .store(now_ms(), Ordering::Relaxed);
}

fn operator_clock(st: &WebState) -> Option<u64> {
    let ms = st.last_operator_activity_ms.load(Ordering::Relaxed);
    if ms <= 0 {
        None
    } else {
        Some(ms as u64)
    }
}

async fn local_report(st: &WebState) -> crate::orchestrate::HostLoad {
    let models = st
        .models
        .model_choices()
        .await
        .into_iter()
        .map(|choice| choice.id)
        .collect::<Vec<_>>();
    let exported = st.models.exported_ids().await;
    let exported_windows = exported_windows_of(st).await;
    let now = now_ms();
    let inflight = st.local_inflight.load(Ordering::Relaxed);
    crate::orchestrate::HostLoad {
        node: st.cfg.node.id.clone(),
        inflight,
        capacity: st.cfg.models.max_inflight.max(1),
        models,
        exported,
        exported_windows,
        roles: published_roles(st),
        active: st.flights.active(),
        progress_ms: st.last_token_ms.load(Ordering::Relaxed),
        stalled: crate::journal::is_stalled(
            inflight,
            st.last_token_ms.load(Ordering::Relaxed),
            now,
        ),
        updated_ms: now,
        coordinator_priority: st.cfg.node.coordinator_priority(),
        coordinator_epoch: st.coordinator_epoch.load(Ordering::Relaxed),
        suspended: st.suspended.load(Ordering::Relaxed),
        last_operator_activity_ms: operator_clock(st),
        usage_rollups: if master_http(&st.cfg).is_some() {
            st.usage.snapshot_rollups()
        } else {
            Vec::new()
        },
    }
}

async fn commit_local_load(st: &WebState, report: &crate::orchestrate::HostLoad) -> bool {
    if (matches!(st.cfg.node.mode, NodeMode::Master) || master_http(&st.cfg).is_none())
        && crate::idle::persist_row(&st.db, report).await.is_err()
    {
        return false;
    }
    if let Ok(mut guard) = st.loads.lock() {
        guard.insert(report.node.clone(), report.clone());
    }
    true
}

pub(crate) async fn publish_load(st: &WebState) {
    let report = local_report(st).await;
    let Some(base) = master_http(&st.cfg) else {
        let _ = commit_local_load(st, &report).await;
        if !report.suspended {
            st.wake_gated.store(false, Ordering::Relaxed);
        }
        return;
    };
    if let Ok(mut guard) = st.loads.lock() {
        guard.insert(report.node.clone(), report.clone());
    }
    let client = hub_client(&st.cfg, 8);
    let url = format!("{}/api/internal/load", base.trim_end_matches('/'));
    if let Ok(resp) = client.post(url).json(&report).send().await {
        if resp.status().is_success() {
            st.usage.mark_rollups_sent(&report.usage_rollups);
            if !report.suspended {
                st.wake_gated.store(false, Ordering::Relaxed);
            }
        }
    }
}

async fn collect_board(st: &WebState) -> Vec<crate::orchestrate::HostLoad> {
    let mut map: HashMap<String, crate::orchestrate::HostLoad> = HashMap::new();
    if let Some(base) = master_http(&st.cfg) {
        let client = hub_client(&st.cfg, 8);
        let url = format!("{}/api/internal/load", base.trim_end_matches('/'));
        if let Ok(resp) = client.get(url).send().await {
            if let Ok(rows) = resp.json::<Vec<crate::orchestrate::HostLoad>>().await {
                for row in rows {
                    map.insert(row.node.clone(), row);
                }
            }
        }
    }
    if let Ok(guard) = st.loads.lock() {
        for (node, row) in guard.iter() {
            map.insert(node.clone(), row.clone());
        }
    }
    let models = st
        .models
        .model_choices()
        .await
        .into_iter()
        .map(|choice| choice.id)
        .collect();
    let exported = st.models.exported_ids().await;
    let exported_windows = exported_windows_of(st).await;
    let now = now_ms();
    let inflight = st.local_inflight.load(Ordering::Relaxed);
    let mine = crate::orchestrate::HostLoad {
        node: st.cfg.node.id.clone(),
        inflight,
        capacity: st.cfg.models.max_inflight.max(1),
        models,
        exported,
        exported_windows,
        roles: published_roles(st),
        active: st.flights.active(),
        progress_ms: st.last_token_ms.load(Ordering::Relaxed),
        stalled: crate::journal::is_stalled(
            inflight,
            st.last_token_ms.load(Ordering::Relaxed),
            now,
        ),
        updated_ms: now,
        coordinator_priority: st.cfg.node.coordinator_priority(),
        coordinator_epoch: st.coordinator_epoch.load(Ordering::Relaxed),
        suspended: st.suspended.load(Ordering::Relaxed),
        last_operator_activity_ms: operator_clock(st),
        usage_rollups: Vec::new(),
    };
    map.insert(mine.node.clone(), mine);
    map.into_values().collect()
}

async fn wait_for_seat(st: &WebState, seat_models: &[String], current: &str) -> Option<String> {
    let timeout = st.cfg.models.seat_wait_timeout_secs.max(1);
    let deadline = now_ms() + (timeout as i64) * 1000;
    loop {
        let board = collect_board(st).await;
        let now = now_ms();
        if crate::orchestrate::seat_ready(current, &board, now) {
            return Some(current.to_string());
        }
        if let Some(ready) = seat_models
            .iter()
            .find(|model| crate::orchestrate::seat_ready(model, &board, now))
        {
            return Some(ready.clone());
        }
        if now >= deadline || !crate::orchestrate::seat_wait_alive(seat_models, &board, now) {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    }
}

pub(crate) async fn idle_loop(st: Arc<WebState>) {
    if !matches!(st.cfg.node.mode, NodeMode::Master) {
        return;
    }
    let mut next_poke = now_ms() + (st.cfg.idle_jobs.poke_min_secs.max(1) as i64) * 1000;
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
        if !st.cfg.idle_jobs.enabled || !st.idle.loads_allowed() {
            continue;
        }
        let board = collect_board(&st).await;
        let closed = st
            .idle
            .fail_closed
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let graphs = st.flights.active().len() as u32;
        let quiet = crate::idle::mesh_quiet(
            graphs,
            st.local_inflight.load(Ordering::Relaxed),
            &board,
            now_ms(),
            st.cfg.idle_jobs.idle_threshold_secs,
            &closed,
            st.idle.registry_loaded.load(Ordering::SeqCst),
            st.idle.persist_fault_latched.load(Ordering::SeqCst),
        );
        if !quiet {
            continue;
        }
        let now = now_ms();
        if now < next_poke {
            continue;
        }
        let (hour, minute) = crate::idle::local_hm();
        if !crate::idle::in_waking_hours(&st.cfg.idle_jobs.waking_hours, hour, minute) {
            continue;
        }
        run_idle_job(&st).await;
        let span = st
            .cfg
            .idle_jobs
            .poke_max_secs
            .saturating_sub(st.cfg.idle_jobs.poke_min_secs)
            .max(1);
        let jitter = (now as u64 % span) + st.cfg.idle_jobs.poke_min_secs;
        next_poke = now + (jitter as i64) * 1000;
    }
}

async fn run_idle_job(st: &WebState) {
    if let Ok(notes) = st.db.list_channel_memory("general").await {
        let mut seen = std::collections::HashSet::new();
        let mut dup = Vec::new();
        for note in notes {
            let key = note.content.chars().take(80).collect::<String>();
            if !seen.insert(key) {
                dup.push(note.source_path);
            }
        }
        if !dup.is_empty() {
            let body = format!("Idle digest of duplicate notes: {}", dup.join(", "));
            write_tier0(st, "general", "memory/idle-digest", &body).await;
        }
    }
    if let Ok(Some(ch)) = st.db.get_channel("free/lounge").await {
        if ch.visibility == "public" || ch.visibility == "shared" {
            let _ = st
                .db
                .append_message(&SessionMessage {
                    channel_id: "free/lounge".into(),
                    thread_id: "main".into(),
                    seq: 0,
                    author: st.cfg.node.id.clone(),
                    content: "Idle banter: the mesh is quiet.".into(),
                    created_at_ms: now_ms(),
                })
                .await;
        }
    }
    if let Some(root) = st.cfg.git.bare_repos_root.as_deref() {
        for name in &st.cfg.idle_jobs.red_blue_repos {
            let repos = crate::git_sync::discover_bare_repos(std::path::Path::new(root));
            if let Some((_, path)) = repos.into_iter().find(|(n, _)| n == name) {
                let dream = std::env::temp_dir().join(format!("dream-{}-{}", name, now_ms()));
                let _ = crate::git_cmd::clone_from(&path)
                    .args([
                        "clone",
                        "--quiet",
                        path.to_str().unwrap_or(""),
                        dream.to_str().unwrap_or(""),
                    ])
                    .status();
                write_tier0(
                    st,
                    name,
                    "memory/red-blue",
                    &format!("Red/Blue audit opened dream worktree for {name}. Approve is required before any patch lands."),
                )
                .await;
            }
        }
    }
}

async fn write_tier0(st: &WebState, channel: &str, path: &str, body: &str) {
    let id = blake3::hash(format!("idle:{channel}:{path}:{}", now_ms()).as_bytes())
        .to_hex()
        .to_string();
    let hash = blake3::hash(body.as_bytes()).to_hex().to_string();
    let entry = ContextEntry {
        id: id.clone(),
        namespace: channel.to_string(),
        entry_type: EntryType::Learned as i32,
        source_path: path.to_string(),
        content: body.to_string(),
        content_hash: hash,
        embedding: Vec::new(),
        origin_node: st.cfg.node.id.clone(),
        updated_at_ms: now_ms(),
        ..Default::default()
    };
    if st.db.upsert_proto(&entry, true).await.is_ok() {
        let _ = st.db.set_trust_tier(&id, Some(0)).await;
    }
}

pub(crate) async fn heartbeat(st: &WebState) {
    publish_load(st).await;
    let now = now_ms();
    if st.local_inflight.load(Ordering::Relaxed) > 0 {
        for channel in st.flights.channels() {
            set_live(st, &channel, "reply", now + 20_000);
        }
    }
    if st.local_inflight.load(Ordering::Relaxed) > 0 {
        let _ = crate::journal::renew_claimed(&st.db, now).await;
        let _ = crate::journal::renew_open(&st.db, &st.cfg.node.id, now).await;
        if let Ok(rows) = crate::journal::held_open(&st.db, &st.cfg.node.id).await {
            for row in rows {
                post_checkpoint(st, &row).await;
            }
        }
    }
    let _ = crate::journal::expire_claimed(&st.db, now).await;
    replay_outbox(st).await;
    sweep_debates(st).await;
}

#[derive(Serialize, Deserialize)]
struct JournalBody {
    attempt_id: String,
    scope: String,
    attempt_no: i64,
    channel: String,
    thread: String,
    author: String,
    content: String,
    sync_hub: bool,
}

#[derive(Serialize, Deserialize)]
struct JournalResp {
    status: String,
    seq: i64,
}

async fn handle_journal(
    State(st): State<Arc<WebState>>,
    Json(body): Json<JournalBody>,
) -> Result<Json<JournalResp>, StatusCode> {
    if body.attempt_id.trim().is_empty() || body.channel.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let visibility = channel_visibility(&st, &body.channel).await;
    let private_thread = st
        .db
        .thread_visibility(&body.channel, &body.thread)
        .await
        .unwrap_or_default()
        == "private";
    if (visibility != "public" && visibility != "shared") || private_thread {
        return Err(StatusCode::FORBIDDEN);
    }
    apply_journal(&st, &body)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn handle_debate_checkpoint(
    State(st): State<Arc<WebState>>,
    Json(body): Json<crate::journal::Checkpoint>,
) -> StatusCode {
    if body.channel_id.trim().is_empty() || body.holder.trim().is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    match crate::journal::save_checkpoint(&st.db, &body).await {
        Ok(()) => StatusCode::OK,
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

async fn apply_journal(st: &WebState, body: &JournalBody) -> Result<JournalResp, ()> {
    match crate::journal::judge(&st.db, &body.scope, &body.attempt_id, body.attempt_no)
        .await
        .map_err(|_| ())?
    {
        crate::journal::Accept::Stale => Ok(JournalResp {
            status: "stale".into(),
            seq: 0,
        }),
        crate::journal::Accept::Ack {
            seq,
            duplicate: true,
        } => Ok(JournalResp {
            status: "acked".into(),
            seq,
        }),
        crate::journal::Accept::Ack {
            duplicate: false, ..
        } => {
            let msg = SessionMessage {
                channel_id: body.channel.clone(),
                thread_id: body.thread.clone(),
                seq: 0,
                author: body.author.clone(),
                content: body.content.clone(),
                created_at_ms: 0,
            };
            let stored = if body.sync_hub {
                st.db.append_public_message(&msg).await.map_err(|_| ())?
            } else {
                local_append(st, msg).await
            };
            if body.sync_hub {
                let _ = st
                    .db
                    .record_audit(
                        &st.cfg.node.id,
                        "chat.reply",
                        &stored.channel_id,
                        &stored.thread_id,
                        &stored.content,
                    )
                    .await;
            }
            let decided = crate::journal::remember(
                &st.db,
                &body.scope,
                &body.attempt_id,
                body.attempt_no,
                stored.seq as i64,
            )
            .await
            .map_err(|_| ())?;
            match decided {
                crate::journal::Accept::Stale => Ok(JournalResp {
                    status: "stale".into(),
                    seq: 0,
                }),
                crate::journal::Accept::Ack { seq, .. } => Ok(JournalResp {
                    status: "acked".into(),
                    seq,
                }),
            }
        }
    }
}

async fn post_journal(st: &WebState, body: &JournalBody) -> Option<JournalResp> {
    let base = master_http(&st.cfg)?;
    if matches!(st.cfg.node.mode, NodeMode::Master) {
        return None;
    }
    let url = format!("{}/api/internal/journal", base.trim_end_matches('/'));
    let resp = hub_client(&st.cfg, 8)
        .post(url)
        .json(body)
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.json().await.ok()
}

async fn post_checkpoint(st: &WebState, row: &crate::journal::Checkpoint) {
    if matches!(st.cfg.node.mode, NodeMode::Master) {
        return;
    }
    let Some(base) = master_http(&st.cfg) else {
        return;
    };
    let url = format!("{}/api/internal/debate", base.trim_end_matches('/'));
    let _ = hub_client(&st.cfg, 8).post(url).json(row).send().await;
}

async fn replay_outbox(st: &WebState) {
    let Ok(rows) = crate::journal::pending_done(&st.db).await else {
        return;
    };
    for row in rows {
        deliver_outbox(st, &row).await;
    }
}

async fn deliver_outbox(st: &WebState, row: &crate::journal::Outbox) {
    let now = now_ms();
    if let Ok(Some(_)) = crate::journal::find_exact(
        &st.db,
        &row.channel_id,
        &row.thread_id,
        &row.author,
        &row.body,
    )
    .await
    {
        let _ = crate::journal::ack(&st.db, &row.attempt_id, now).await;
        return;
    }
    let body = JournalBody {
        attempt_id: row.attempt_id.clone(),
        scope: crate::journal::scope_key(
            &row.channel_id,
            &row.thread_id,
            row.round_no as u32,
            &row.role,
        ),
        attempt_no: row.attempt_no,
        channel: row.channel_id.clone(),
        thread: row.thread_id.clone(),
        author: row.author.clone(),
        content: row.body.clone(),
        sync_hub: row.sync_hub,
    };
    let decided = if row.sync_hub && !matches!(st.cfg.node.mode, NodeMode::Master) {
        match post_journal(st, &body).await {
            Some(resp) => resp,
            None => return,
        }
    } else {
        match apply_journal(st, &body).await {
            Ok(resp) => resp,
            Err(()) => return,
        }
    };
    if decided.status == "stale" {
        let _ = crate::journal::mark_stale(&st.db, &row.attempt_id, now).await;
        return;
    }
    if decided.status == "acked" {
        if row.sync_hub && !matches!(st.cfg.node.mode, NodeMode::Master) {
            let _ = copy_hub_seq(
                st,
                &row.channel_id,
                &row.thread_id,
                decided.seq.max(0) as u64,
                &row.author,
                &row.body,
                now,
            )
            .await;
        }
        let _ = crate::journal::ack(&st.db, &row.attempt_id, now).await;
    }
}

async fn copy_hub_seq(
    st: &WebState,
    channel: &str,
    thread: &str,
    seq: u64,
    author: &str,
    content: &str,
    created_at_ms: i64,
) -> Result<(), ()> {
    if seq == 0 {
        return Ok(());
    }
    if let Ok(Some(existing)) = st.db.message_record(channel, thread, seq).await {
        let same = existing.get("author").and_then(|v| v.as_str()) == Some(author)
            && existing.get("content").and_then(|v| v.as_str()) == Some(content);
        if !same {
            let _ = local_append(
                st,
                SessionMessage {
                    channel_id: channel.to_string(),
                    thread_id: thread.to_string(),
                    seq: 0,
                    author: author.to_string(),
                    content: content.to_string(),
                    created_at_ms,
                },
            )
            .await;
            return Ok(());
        }
    }
    st.db
        .append_message(&SessionMessage {
            channel_id: channel.to_string(),
            thread_id: thread.to_string(),
            seq,
            author: author.to_string(),
            content: content.to_string(),
            created_at_ms,
        })
        .await
        .map_err(|_| ())
}

async fn sweep_debates(st: &WebState) {
    let now = now_ms();
    let Ok(rows) = crate::journal::expired_open(&st.db, now).await else {
        return;
    };
    for mut row in rows {
        row.status = "degraded".into();
        row.updated_ms = now;
        row.lease_until_ms = now;
        if crate::journal::save_checkpoint(&st.db, &row).await.is_err() {
            continue;
        }
        let content = format!(
            "Debate stopped at round {}. The coordinator lease expired before the debate closed. The last saved reply stays in the thread.",
            row.round_no
        );
        let visibility = channel_visibility(st, &row.channel_id).await;
        let private_thread = st
            .db
            .thread_visibility(&row.channel_id, &row.thread_id)
            .await
            .unwrap_or_default()
            == "private";
        let sync_hub = (visibility == "public" || visibility == "shared") && !private_thread;
        let body = JournalBody {
            attempt_id: crate::journal::attempt_id(
                &row.holder,
                &row.channel_id,
                &row.thread_id,
                "recover",
                row.round_no as u32,
                1,
            ),
            scope: format!("{}\n{}\nrecover", row.channel_id, row.thread_id),
            attempt_no: 1,
            channel: row.channel_id.clone(),
            thread: row.thread_id.clone(),
            author: "journal".into(),
            content,
            sync_hub,
        };
        if !sync_hub
            || matches!(st.cfg.node.mode, NodeMode::Master)
            || master_http(&st.cfg).is_none()
        {
            let _ = apply_journal(st, &body).await;
        } else if let Some(resp) = post_journal(st, &body).await {
            if resp.status == "acked" && resp.seq > 0 {
                let _ = copy_hub_seq(
                    st,
                    &row.channel_id,
                    &row.thread_id,
                    resp.seq as u64,
                    &body.author,
                    &body.content,
                    now,
                )
                .await;
            }
        }
    }
}

async fn persist_debate(
    st: &WebState,
    rolling: &crate::roles::Rolling,
    channel: &str,
    thread: &str,
    round_no: u32,
    max_rounds: u32,
    attempt_no: u32,
    status: &str,
) {
    let now = now_ms();
    let row = crate::journal::Checkpoint {
        channel_id: channel.to_string(),
        thread_id: thread.to_string(),
        round_no: round_no as i64,
        max_rounds: max_rounds as i64,
        question: rolling.question.clone(),
        candidate: rolling.candidate.clone(),
        open_issues: rolling.open_issues.join("\n"),
        delta: rolling.delta.join("\n"),
        attempt_no: attempt_no as i64,
        holder: st.cfg.node.id.clone(),
        lease_until_ms: now + crate::journal::FRESH_MS,
        status: status.to_string(),
        updated_ms: now,
    };
    if crate::journal::save_checkpoint(&st.db, &row).await.is_ok() {
        post_checkpoint(st, &row).await;
    }
}

async fn graph_error(
    st: &WebState,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    channel: &str,
    thread: &str,
    reply: &str,
    sync_hub: bool,
    text: &str,
) {
    let _ = tx
        .send(StreamEvent::Status {
            text: text.to_string(),
            model: String::new(),
        })
        .await;
    let stored = store_message(
        st,
        SessionMessage {
            channel_id: channel.to_string(),
            thread_id: thread.to_string(),
            seq: 0,
            author: "error".into(),
            content: text.to_string(),
            created_at_ms: 0,
        },
        sync_hub,
        "",
    )
    .await;
    let _ = tx
        .send(StreamEvent::Saved {
            seq: stored.seq,
            thread: reply.to_string(),
            model: "error".into(),
            last: true,
        })
        .await;
}

async fn run_role_graph(
    st: &Arc<WebState>,
    tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    graph: &crate::roles::RoleGraph,
    max_rounds: u32,
    ctx: &str,
    turns: &[ChatTurn],
    audit: &Option<serde_json::Value>,
    channel: &str,
    thread: &str,
    reply_name: &str,
    sync_hub: bool,
    prompt: &str,
    prompt_override: &str,
    think: Option<bool>,
    effort: Option<String>,
    ui_tools: bool,
) {
    let order: Vec<String> = graph
        .steps
        .iter()
        .filter(|step| !step.models.is_empty())
        .map(|step| format!("{} ({})", step.role, step.models.join(", ")))
        .collect();
    let _ = tx
        .send(StreamEvent::Status {
            text: format!(
                "Role graph fixed: {}. Seats speak in that order, then the first step again, up to {max_rounds} rounds.",
                order.join(" → ")
            ),
            model: String::new(),
        })
        .await;
    let notice = format!(
        "Role graph fixed: {}. Seats speak in that order, then the first step again, up to {max_rounds} rounds.",
        order.join(" → ")
    );
    let _ = store_message(
        st,
        SessionMessage {
            channel_id: channel.to_string(),
            thread_id: thread.to_string(),
            seq: 0,
            author: "notice".into(),
            content: notice,
            created_at_ms: 0,
        },
        sync_hub,
        "{\"notice\":true}",
    )
    .await;
    let mut rolling = crate::roles::Rolling::new(prompt);
    let mut candidate_seq = 0u64;
    let mut first = true;
    let mut closed = false;
    let patch_audit_on = crate::patch_audit::active(channel, crate::roles::graph_pass(graph).len());
    if patch_audit_on {
        patch_audit_set_live(st, channel, thread, true, "");
    }
    st.pulse.touch(channel, thread, |pulse| {
        pulse.debate_started_ms = now_ms();
        pulse.max_rounds = max_rounds;
        pulse.awaiting = true;
        pulse.effort = effort.clone().unwrap_or_default();
    });
    'rounds: for round in 1..=max_rounds {
        rolling.consensus = false;
        let speakers = crate::roles::graph_pass(graph);
        let mut pass_verdicts = Vec::new();
        let mut seat_at = 0usize;
        while seat_at < speakers.len() {
            let (model, role) = &speakers[seat_at];
            note_turn(
                st,
                channel,
                thread,
                model,
                role.as_str(),
                round,
                max_rounds,
                seat_at as u32 + 1,
                effort.as_deref().unwrap_or(""),
            );
            let _ = tx
                .send(StreamEvent::Status {
                    text: format!(
                        "Debate round {round}/{max_rounds}: {model} as {}...",
                        role.as_str()
                    ),
                    model: model.clone(),
                })
                .await;
            let mut check_summary = String::new();
            if patch_audit_on && crate::patch_audit::eligible_auditor(&rolling, role.as_str()) {
                check_summary = patch_audit_preaudit(st, channel, thread, &rolling.candidate).await;
            }
            let brief = if first {
                String::new()
            } else {
                let seat = crate::roles::preference_line(&board_weights(st));
                let mut text =
                    crate::roles::render_round(&rolling, *role, model, round, max_rounds);
                if !seat.is_empty() && matches!(role, crate::roles::Role::Architect) {
                    text = format!("{seat}\n{text}");
                }
                if patch_audit_on {
                    text.push_str(&crate::patch_audit::audit_block(
                        &rolling,
                        &check_summary,
                        crate::patch_audit::eligible_auditor(&rolling, role.as_str()),
                    ));
                }
                text
            };
            let debate_turns = if first {
                turns.to_vec()
            } else {
                vec![ChatTurn {
                    role: "user".into(),
                    text: brief,
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                }]
            };
            let rebuilt = if first {
                ctx.to_string()
            } else {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(45),
                    prompt_for(st, channel, thread, prompt, model, prompt_override),
                )
                .await
                {
                    Ok(Ok(text)) => text,
                    _ => ctx.to_string(),
                }
            };
            first = false;
            let ticket = open_flight(st, channel, thread, thread, model);
            let ok = run_one_reply(
                st.clone(),
                model.clone(),
                format!("{rebuilt}\n\n{}", role_seat(st, *role).await),
                debate_turns,
                tx.clone(),
                audit.clone(),
                channel.to_string(),
                thread.to_string(),
                reply_name.to_string(),
                sync_hub,
                Arc::new(AtomicUsize::new(1)),
                false,
                ticket,
                round,
                1,
                role.as_str().to_string(),
                true,
                think,
                effort.clone(),
                ui_tools,
            )
            .await;
            if !ok {
                rolling.note(format!(
                    "{model} as {} did not answer. The graph stays on the assigned seats.",
                    role.as_str()
                ));
                seat_at += 1;
                continue;
            }
            let latest = st
                .db
                .load_thread(channel, thread, 500)
                .await
                .unwrap_or_default();
            let Some(message) = latest_reply(&latest, model) else {
                seat_at += 1;
                continue;
            };
            let mut piece = crate::roles::compact_reply(&message.content);
            if crate::roles::channel_mode(channel) == crate::roles::ChannelMode::Debate {
                piece.patch.clear();
            }
            if !piece.patch.is_empty() {
                candidate_seq = message.seq;
            }
            if let Some(vote) = crate::roles::auto_vote(&piece) {
                if candidate_seq > 0 {
                    let note = match &piece.verdict {
                        crate::roles::Verdict::Reject(line) => format!("debate: {line}"),
                        crate::roles::Verdict::Consensus => "debate: consensus".into(),
                        crate::roles::Verdict::Open => String::new(),
                    };
                    let _ = st
                        .db
                        .record_operator_vote(channel, thread, candidate_seq, vote, &note)
                        .await;
                }
            }
            if patch_audit_on {
                settle_patch_audit(
                    st,
                    &mut rolling,
                    channel,
                    thread,
                    model,
                    role.as_str(),
                    round,
                    message.seq,
                    &message.content,
                    piece.clone(),
                )
                .await;
                patch_audit_set_live(st, channel, thread, true, &rolling.candidate);
            } else {
                rolling.fold(model, piece.clone());
            }
            pass_verdicts.push(piece.verdict.clone());
            if crate::roles::channel_mode(channel) != crate::roles::ChannelMode::Debate
                && !rolling.candidate.trim().is_empty()
            {
                let public = channel_is_public(st, channel).await;
                if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
                    rolling.note(crate::ir::alignment_note(&repo, &rolling.candidate));
                }
            }
            let agreed =
                crate::roles::pass_agreed(&pass_verdicts) && pass_verdicts.len() == speakers.len();
            let state = if agreed { "consensus" } else { "open" };
            persist_debate(st, &rolling, channel, thread, round, max_rounds, 1, state).await;
            st.events.emit(
                "debate.round",
                serde_json::json!({
                    "channel": channel,
                    "thread": thread,
                    "round": round,
                    "seat": seat_at + 1,
                    "model": model,
                    "role": role.as_str(),
                    "agreed": agreed,
                }),
            );
            let consensus_now = matches!(piece.verdict, crate::roles::Verdict::Consensus);
            if crate::roles::channel_mode(channel) == crate::roles::ChannelMode::Code
                && crate::roles::code_stops(consensus_now, rolling.open_issues.is_empty())
            {
                closed = true;
                break 'rounds;
            }
            match crate::roles::graph_next(&speakers, seat_at) {
                Some(next) => seat_at = next,
                None if crate::roles::channel_mode(channel)
                    == crate::roles::ChannelMode::Debate
                    && crate::roles::graph_stops(agreed, rolling.open_issues.is_empty()) =>
                {
                    closed = true;
                    break 'rounds;
                }
                None => break,
            }
        }
        if round == max_rounds {
            closed = true;
        }
    }
    let last_seq = st
        .db
        .load_thread(channel, thread, 100)
        .await
        .ok()
        .and_then(|rows| rows.last().map(|row| row.seq))
        .unwrap_or(0);
    let _ = tx
        .send(StreamEvent::Saved {
            seq: last_seq,
            thread: reply_name.to_string(),
            model: String::new(),
            last: true,
        })
        .await;
    persist_debate(
        st, &rolling, channel, thread, max_rounds, max_rounds, 1, "done",
    )
    .await;
    let _ = closed;
    st.pulse.touch(channel, thread, |pulse| {
        pulse.awaiting = false;
        pulse.stage = if closed {
            "done".into()
        } else {
            pulse.stage.clone()
        };
        pulse.updated_ms = now_ms();
    });
    patch_audit_clear_live(st, channel, thread);
}

fn patch_audit_set_live(st: &WebState, channel: &str, thread: &str, active: bool, candidate: &str) {
    if let Ok(mut map) = st.patch_audit.lock() {
        map.insert(
            crate::patch_audit::live_key(channel, thread),
            crate::patch_audit::Live {
                active,
                candidate: candidate.to_string(),
            },
        );
    }
}

fn patch_audit_clear_live(st: &WebState, channel: &str, thread: &str) {
    if let Ok(mut map) = st.patch_audit.lock() {
        map.remove(&crate::patch_audit::live_key(channel, thread));
    }
}

fn patch_audit_live_active(st: &WebState, channel: &str, thread: &str) -> bool {
    st.patch_audit
        .lock()
        .ok()
        .and_then(|map| {
            map.get(&crate::patch_audit::live_key(channel, thread))
                .map(|live| live.active)
        })
        .unwrap_or(false)
}

async fn patch_audit_chat_branch(st: &WebState, channel: &str, thread: &str) -> String {
    let key = setting_key("br", &format!("{channel}\n{thread}"));
    st.db.get_setting(&key).await.unwrap_or_default()
}

async fn patch_audit_preaudit(st: &WebState, channel: &str, thread: &str, patch: &str) -> String {
    let public = channel_is_public(st, channel).await;
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) else {
        return String::new();
    };
    let Ok(root) = crate::sandbox::root(&st.cfg) else {
        return String::new();
    };
    let current = patch_audit_chat_branch(st, channel, thread).await;
    let git_ref = crate::patch_audit::target_ref(&current);
    crate::patch_audit::preaudit_check(&root, &repo, &git_ref, patch, &st.cfg.git.verify_command)
        .await
}

async fn settle_patch_audit(
    st: &WebState,
    rolling: &mut crate::roles::Rolling,
    channel: &str,
    thread: &str,
    model: &str,
    seat: &str,
    round: u32,
    seq: u64,
    reply: &str,
    mut piece: crate::roles::Piece,
) {
    let incoming = piece.patch.clone();
    piece.patch.clear();
    rolling.fold(model, piece);
    let eligible = crate::patch_audit::eligible_auditor(rolling, seat);
    let mut released = rolling.candidate.trim().is_empty();
    if eligible {
        let parsed = crate::patch_audit::parse_patch_verdict(reply);
        let (verdict, reason) = parsed.unwrap_or((
            crate::patch_audit::PatchVerdict::Reject,
            "missing patch verdict".into(),
        ));
        match verdict {
            crate::patch_audit::PatchVerdict::Approve => {
                if rolling.patch_rejectors.iter().any(|have| have == seat) {
                    rolling.note(format!(
                        "- [{seat}] PATCH_APPROVE ignored; this seat already rejected {}",
                        rolling.candidate_turn_id
                    ));
                } else {
                    match patch_audit_commit(st, channel, thread, &rolling.candidate, seat).await {
                        Ok(summary) => {
                            rolling.note(format!("- [{seat}] PATCH_APPROVE: {summary}"));
                            crate::patch_audit::clear_candidate(rolling);
                            rolling.patch_rejectors.clear();
                            released = true;
                        }
                        Err(err) => {
                            rolling.apply_failed = err.chars().take(800).collect();
                            rolling
                                .note(format!("- [{seat}] apply_failed: {}", rolling.apply_failed));
                            rolling.candidate.clear();
                            rolling.candidate_author.clear();
                            rolling.candidate_author_seat.clear();
                            rolling.candidate_turn_id.clear();
                            released = true;
                        }
                    }
                }
            }
            crate::patch_audit::PatchVerdict::Reject => {
                let why = if reason.trim().is_empty() {
                    "rejected".to_string()
                } else {
                    reason
                };
                rolling.note(format!("- [{seat}] PATCH_REJECT: {why}"));
                if !rolling.patch_rejectors.iter().any(|have| have == seat) {
                    rolling.patch_rejectors.push(seat.to_string());
                }
                crate::patch_audit::clear_candidate(rolling);
                released = true;
            }
        }
    }
    if released && !incoming.trim().is_empty() {
        let turn_id = format!("{round}:{seat}:{seq}");
        crate::patch_audit::accept_candidate(rolling, model, seat, &turn_id, &incoming);
        rolling.patch_rejectors.clear();
    }
}

async fn patch_audit_commit(
    st: &WebState,
    channel: &str,
    thread: &str,
    diff: &str,
    auditor_seat: &str,
) -> Result<String, String> {
    let public = channel_is_public(st, channel).await;
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) else {
        return Err("no repository is configured for this channel".into());
    };
    let root = crate::sandbox::root(&st.cfg)?;
    let current = patch_audit_chat_branch(st, channel, thread).await;
    let (branch, summary) = crate::patch_audit::commit_approved(
        &root,
        &repo,
        channel,
        thread,
        &current,
        diff,
        auditor_seat,
    )?;
    if !crate::patch_audit::side_branch(&current) {
        let key = setting_key("br", &format!("{channel}\n{thread}"));
        st.db
            .set_setting(&key, &branch)
            .await
            .map_err(|err| err.to_string())?;
    }
    Ok(summary)
}

async fn round_or_shrink(
    st: &WebState,
    model: &str,
    ctx: &str,
    turns: &mut Vec<ChatTurn>,
    local_tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    ticket: &mut crate::flights::Ticket,
    audit: Option<serde_json::Value>,
    think: Option<bool>,
    effort: Option<&str>,
    flight: u32,
    allow_tools: Option<bool>,
    session: &crate::tools::SessionTools,
) -> Round {
    match one_round(
        st,
        model,
        ctx,
        turns,
        local_tx,
        ticket,
        audit,
        think,
        effort,
        allow_tools,
        session,
    )
    .await
    {
        Round::Failed(err) if crate::tools::context_error(&err) => {
            crate::tools::evict_flight(turns, flight as usize);
            one_round(
                st,
                model,
                ctx,
                turns,
                local_tx,
                ticket,
                None,
                think,
                effort,
                allow_tools,
                session,
            )
            .await
        }
        other => other,
    }
}

async fn one_round(
    st: &WebState,
    model: &str,
    ctx: &str,
    turns: &[ChatTurn],
    local_tx: &tokio::sync::mpsc::Sender<StreamEvent>,
    ticket: &mut crate::flights::Ticket,
    audit: Option<serde_json::Value>,
    think: Option<bool>,
    effort: Option<&str>,
    allow_tools: Option<bool>,
    session: &crate::tools::SessionTools,
) -> Round {
    let call = dispatch_chat(
        st,
        model,
        ctx,
        turns,
        local_tx.clone(),
        audit,
        think,
        effort,
        allow_tools,
        session,
    );
    tokio::pin!(call);
    tokio::select! {
        biased;
        _ = ticket.until_cancelled() => Round::Cancelled,
        result = &mut call => match result {
            Ok((text, used)) => Round::Text(text, used),
            Err(err) => Round::Failed(format!("{err:#}")),
        },
    }
}

const SUBAGENT_SYSTEM: &str = "You are a sub-agent answering one task for a supervisor. \
Use only the task text. Do not emit an agent, read, grep, web, or fetch fence.";

async fn call_peer(
    base: &str,
    model: &str,
    task: &str,
    ticket: &mut crate::flights::Ticket,
) -> Result<String, PeerErr> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|_| PeerErr::Unreachable)?;
    let pending = client
        .post(format!(
            "{}/api/internal/delegate",
            base.trim_end_matches('/')
        ))
        .json(&serde_json::json!({ "model": model, "task": task }))
        .send();
    tokio::pin!(pending);
    let resp = tokio::select! {
        biased;
        _ = ticket.until_cancelled() => return Err(PeerErr::Cancelled),
        resp = &mut pending => resp.map_err(|_| PeerErr::Unreachable)?,
    };
    if resp.status() == StatusCode::TOO_MANY_REQUESTS {
        let body = resp.text().await.unwrap_or_default();
        return Err(PeerErr::Rejected(body));
    }
    if !resp.status().is_success() {
        return Err(PeerErr::Unreachable);
    }
    let body: serde_json::Value = resp.json().await.map_err(|_| PeerErr::Unreachable)?;
    if let Some(err) = body.get("error").and_then(|v| v.as_str()) {
        if !err.is_empty() {
            return Err(PeerErr::Rejected(err.to_string()));
        }
    }
    Ok(body
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string())
}

async fn execute_delegate(
    st: Arc<WebState>,
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
    channel: String,
    thread: String,
    sync_hub: bool,
    model: String,
    task: String,
    host: String,
    mut ticket: crate::flights::Ticket,
) -> String {
    let local = host == st.cfg.node.id;
    let peer = if local {
        None
    } else {
        neighbor_base(&st, &host)
    };
    let mut run_local = peer.is_none();
    let (mut text, mut cancelled) = if let Some(base) = peer {
        match call_peer(&base, &model, &task, &mut ticket).await {
            Ok(text) => (text, false),
            Err(PeerErr::Cancelled) => (String::new(), true),
            Err(PeerErr::Rejected(reason)) => {
                st.flights.end(ticket.id);
                return format!("rejected: {reason}");
            }
            Err(PeerErr::Unreachable) => {
                run_local = true;
                (String::new(), false)
            }
        }
    } else {
        (String::new(), false)
    };
    if run_local && !cancelled {
        let cap = st.cfg.models.max_inflight.max(1);
        if !local && st.local_inflight.load(Ordering::Relaxed) >= cap {
            st.flights.end(ticket.id);
            return format!("rejected: `{host}` is not reachable and this node is at capacity");
        }
        let _slot = Tracked::enter(st.clone());
        let (local_tx, mut local_rx) = tokio::sync::mpsc::channel::<StreamEvent>(32);
        let acc = Arc::new(Mutex::new(String::new()));
        let acc_pump = acc.clone();
        let forward = tx.clone();
        let label = model.clone();
        let pump = tokio::spawn(async move {
            while let Some(ev) = local_rx.recv().await {
                if let StreamEvent::Delta { text: delta, .. } = &ev {
                    if let Ok(mut guard) = acc_pump.lock() {
                        guard.push_str(delta);
                    }
                }
                let _ = forward.send(stamp(ev, &label)).await;
            }
        });
        let turns = vec![ChatTurn {
            role: "user".into(),
            text: task.clone(),
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        }];
        let sub_session = crate::tools::session_tools(
            crate::tools::ProviderClass::Cloud,
            "private",
            None,
            false,
            false,
            &[],
            false,
        );
        let call = dispatch_chat(
            &st,
            &model,
            SUBAGENT_SYSTEM,
            &turns,
            local_tx.clone(),
            None,
            None,
            None,
            None,
            &sub_session,
        );
        tokio::pin!(call);
        let outcome = tokio::select! {
            biased;
            _ = ticket.until_cancelled() => None,
            result = &mut call => Some(result),
        };
        drop(local_tx);
        let _ = pump.await;
        let streamed = acc.lock().ok().map(|g| g.clone()).unwrap_or_default();
        match outcome {
            None => {
                text = streamed;
                cancelled = true;
            }
            Some(Ok((full, _))) => text = full,
            Some(Err(err)) => text = format!("[ERROR] {err:#}"),
        }
        if !local {
            text = format!("`{host}` was not reachable, so this node ran it.\n{text}");
        }
    }
    let (clean, _) = crate::browse::take_requests(&text);
    if !clean.trim().is_empty() {
        text = clean;
    }
    if cancelled {
        if !text.contains("[cancelled]") {
            if text.is_empty() {
                text = "[cancelled]".into();
            } else {
                text.push_str("\n\n[cancelled]");
            }
        }
        let _ = tx
            .send(StreamEvent::Status {
                text: "cancelled".into(),
                model: model.clone(),
            })
            .await;
    }
    let detail = serde_json::json!({
        "model": model,
        "host": host,
        "cancelled": cancelled,
        "actions": ["subagent"]
    })
    .to_string();
    let _ = store_message(
        &st,
        SessionMessage {
            channel_id: channel,
            thread_id: thread,
            seq: 0,
            author: model.clone(),
            content: text.clone(),
            created_at_ms: 0,
        },
        sync_hub,
        &detail,
    )
    .await;
    st.flights.end(ticket.id);
    text
}

#[derive(Deserialize)]
struct CancelReq {
    channel: String,
    #[serde(default)]
    thread: String,
    model: String,
}

#[derive(Deserialize)]
struct SteerReq {
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    model: String,
    text: String,
}

async fn handle_cancel(
    State(st): State<Arc<WebState>>,
    Json(req): Json<CancelReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let thread = if req.thread.is_empty() {
        "main"
    } else {
        req.thread.as_str()
    };
    let n = st.flights.cancel(&req.channel, thread, &req.model);
    if n == 0 {
        return Err(StatusCode::CONFLICT);
    }
    Ok(Json(serde_json::json!({ "cancelled": n })))
}

async fn handle_steer(
    State(st): State<Arc<WebState>>,
    Json(req): Json<SteerReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let thread = if req.thread.is_empty() {
        "main"
    } else {
        req.thread.as_str()
    };
    let n = st
        .flights
        .steer(&req.channel, thread, &req.model, &req.text);
    if n == 0 {
        return Err(StatusCode::CONFLICT);
    }
    Ok(Json(serde_json::json!({ "steered": n })))
}

#[derive(Deserialize)]
struct FeedbackBody {
    channel: String,
    #[serde(default)]
    thread: String,
    seq: u64,
    vote: i32,
    #[serde(default)]
    note: String,
}

#[derive(Deserialize)]
struct PrefQuery {
    channel: String,
}

async fn handle_feedback(
    State(st): State<Arc<WebState>>,
    Json(body): Json<FeedbackBody>,
) -> Result<StatusCode, StatusCode> {
    if body.vote != 1 && body.vote != -1 {
        return Err(StatusCode::BAD_REQUEST);
    }
    let thread = if body.thread.is_empty() {
        "main".into()
    } else {
        body.thread
    };
    let note: String = body.note.chars().take(800).collect();
    let shown = st
        .db
        .load_shown(&body.channel, &thread, 2000)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let msg = shown
        .iter()
        .find(|m| m.message.seq == body.seq)
        .ok_or(StatusCode::NOT_FOUND)?;
    if crate::models::is_human_role(&msg.message.author) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let prompt = shown
        .iter()
        .rev()
        .skip_while(|m| m.message.seq > body.seq)
        .find(|m| crate::models::is_human_role(&m.message.author))
        .map(|m| m.message.content.clone())
        .unwrap_or_default();
    let reply = msg.message.content.clone();
    st.db
        .record_operator_vote(&body.channel, &thread, body.seq, body.vote, &note)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(text) = crate::adapt::feedback_note(body.vote, &note) {
        let id =
            blake3::hash(format!("feedback:{}:{thread}:{}", body.channel, body.seq).as_bytes())
                .to_hex()
                .to_string();
        store_scored_entry(
            &st,
            &body.channel,
            &id,
            ENTRY_LEARNED,
            &format!("memory/feedback-{}", body.seq),
            &text,
            body.vote,
        )
        .await;
    }
    let exemplar_id =
        blake3::hash(format!("exemplar:{}:{thread}:{}", body.channel, body.seq).as_bytes())
            .to_hex()
            .to_string();
    if body.vote > 0 {
        if let Some(text) = crate::adapt::exemplar_from_reply(&prompt, &reply) {
            store_scored_entry(
                &st,
                &body.channel,
                &exemplar_id,
                ENTRY_EXEMPLAR,
                &format!("memory/exemplar-{}", body.seq),
                &text,
                body.vote,
            )
            .await;
        }
    } else {
        let _ = st.db.delete_entry(&exemplar_id).await;
    }
    Ok(StatusCode::OK)
}

async fn store_scored_entry(
    st: &WebState,
    channel: &str,
    id: &str,
    kind: i32,
    path: &str,
    text: &str,
    vote: i32,
) {
    let next = crate::adapt::next_score(st.db.entry_score(id).await.ok().flatten(), vote);
    if !crate::adapt::score_survives(next) {
        let _ = st.db.delete_entry(id).await;
        return;
    }
    let _ = st.db.put_entry_score(id, next).await;
    let hash = blake3::hash(text.as_bytes()).to_hex().to_string();
    let emb = st.models.embed_text(text).await.unwrap_or_default();
    let entry = ContextEntry {
        id: id.to_string(),
        namespace: channel.to_string(),
        entry_type: kind,
        source_path: path.to_string(),
        content: text.to_string(),
        content_hash: hash,
        embedding: emb,
        origin_node: st.cfg.node.id.clone(),
        updated_at_ms: now_ms(),
        ..Default::default()
    };
    if st.db.upsert_proto(&entry, true).await.is_err() {
        return;
    }
    if channel_is_public(st, channel).await {
        if let Some(url) = master_url(&st.cfg) {
            let env = SyncEnvelope {
                schema_version: 2,
                source_node: st.cfg.node.id.clone(),
                timestamp_ms: now_ms(),
                entries: vec![entry],
                ..Default::default()
            };
            let _ = hub::push_envelope(url, env, &st.cfg.node.id, st.node_key.as_ref()).await;
        }
    }
}

async fn handle_preferences(
    State(st): State<Arc<WebState>>,
    Query(q): Query<PrefQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let rows = st
        .db
        .list_preferences(&q.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "count": rows.len(),
        "pairs": rows.iter().map(|row| serde_json::json!({
            "thread": row.thread_id,
            "prompt_seq": row.prompt_seq,
            "chosen_seq": row.chosen_seq,
            "rejected_seq": row.rejected_seq,
            "source": row.source,
            "exported_at_ms": row.exported_at_ms
        })).collect::<Vec<_>>()
    })))
}

async fn handle_preferences_export(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PrefQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if body.channel.trim().is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if !crate::quarantine::production_visible(&body.channel, None) {
        return Ok(Json(serde_json::json!({ "count": 0, "jsonl": "" })));
    }
    let (jsonl, count) = st
        .db
        .export_preferences_jsonl(&body.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "count": count, "jsonl": jsonl })))
}

async fn handle_load_post(
    State(st): State<Arc<WebState>>,
    Json(body): Json<crate::orchestrate::HostLoad>,
) -> StatusCode {
    if body.node.trim().is_empty() {
        return StatusCode::BAD_REQUEST;
    }
    if matches!(st.cfg.node.mode, NodeMode::Master) && !st.idle.loads_allowed() {
        return StatusCode::SERVICE_UNAVAILABLE;
    }
    if matches!(st.cfg.node.mode, NodeMode::Master) || master_http(&st.cfg).is_none() {
        if crate::idle::persist_row(&st.db, &body).await.is_err() {
            if let Ok(mut closed) = st.idle.fail_closed.lock() {
                closed.insert(body.node.clone());
            }
            if crate::idle::write_marker(&st.idle.state_dir, &body.node).is_err() {
                st.idle.persist_fault_latched.store(true, Ordering::SeqCst);
            }
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
        let _ = crate::idle::remove_marker(&st.idle.state_dir, &body.node);
        if let Ok(mut closed) = st.idle.fail_closed.lock() {
            closed.remove(&body.node);
        }
    }
    if (matches!(st.cfg.node.mode, NodeMode::Master) || master_http(&st.cfg).is_none())
        && !body.usage_rollups.is_empty()
    {
        if let Err(err) = st
            .db
            .apply_usage_rollups(&body.node, &body.usage_rollups)
            .await
        {
            warn!("usage rollup apply failed: {err}");
            return StatusCode::INTERNAL_SERVER_ERROR;
        }
    }
    if let Ok(mut guard) = st.loads.lock() {
        guard.insert(body.node.clone(), body);
    }
    StatusCode::OK
}

async fn handle_load_get(
    State(st): State<Arc<WebState>>,
) -> Result<Json<Vec<crate::orchestrate::HostLoad>>, StatusCode> {
    if matches!(st.cfg.node.mode, NodeMode::Master)
        && !st.idle.registry_loaded.load(Ordering::SeqCst)
    {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let rows = st
        .loads
        .lock()
        .map(|guard| guard.values().cloned().collect())
        .unwrap_or_default();
    Ok(Json(rows))
}

#[derive(Deserialize)]
struct DelegateReq {
    model: String,
    task: String,
}

async fn handle_delegate(
    State(st): State<Arc<WebState>>,
    Json(req): Json<DelegateReq>,
) -> axum::response::Response {
    if !st.cfg.models.sub_agents {
        return (
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error": "sub-agents are disabled"})),
        )
            .into_response();
    }
    let cap = st.cfg.models.max_inflight.max(1);
    if st.local_inflight.load(Ordering::Relaxed) >= cap {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({"error": "at capacity"})),
        )
            .into_response();
    }
    let _slot = Tracked::enter(st.clone());
    let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamEvent>(32);
    let model = req.model.clone();
    let turns = vec![ChatTurn {
        role: "user".into(),
        text: req.task,
        attachments: vec![],
        tool_calls: vec![],
        tool_call_id: String::new(),
    }];
    let st2 = st.clone();
    let model2 = model.clone();
    let produce = async move {
        let sub_session = crate::tools::session_tools(
            crate::tools::ProviderClass::Cloud,
            "private",
            None,
            false,
            false,
            &[],
            false,
        );
        dispatch_chat(
            &st2,
            &model2,
            SUBAGENT_SYSTEM,
            &turns,
            tx,
            None,
            None,
            None,
            None,
            &sub_session,
        )
        .await
    };
    tokio::pin!(produce);
    let streamed = async {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::Delta { text: delta, .. } = &ev {
                text.push_str(delta);
            }
        }
        text
    };
    let (result, streamed) = tokio::join!(produce, streamed);
    let text = match result {
        Ok((full, _)) if !full.is_empty() => full,
        Ok(_) => streamed,
        Err(err) => format!("[ERROR] {err:#}"),
    };
    let (clean, _) = crate::browse::take_requests(&text);
    let text = if clean.trim().is_empty() { text } else { clean };
    Json(serde_json::json!({ "text": text, "model": model })).into_response()
}

fn open_flight(
    st: &WebState,
    channel: &str,
    thread: &str,
    also: &str,
    model: &str,
) -> crate::flights::Ticket {
    let ticket = st.flights.begin(channel, thread, model);
    if also != thread {
        st.flights.also(ticket.id, also);
    }
    ticket
}

async fn run_one_reply(
    st: Arc<WebState>,
    model: String,
    mut ctx: String,
    mut turns: Vec<ChatTurn>,
    tx: tokio::sync::mpsc::Sender<StreamEvent>,
    audit: Option<serde_json::Value>,
    channel: String,
    thread: String,
    reply_thread: String,
    sync_hub: bool,
    left: Arc<AtomicUsize>,
    send_saved: bool,
    mut ticket: crate::flights::Ticket,
    round_no: u32,
    attempt_no: u32,
    role_name: String,
    role_seat: bool,
    think: Option<bool>,
    effort: Option<String>,
    ui_tools: bool,
) -> bool {
    let _slot = Tracked::enter(st.clone());
    let actor_id = st
        .usage_actors
        .lock()
        .ok()
        .and_then(|guard| guard.get(&format!("{channel}\n{thread}")).cloned())
        .unwrap_or_else(|| st.cfg.node.id.clone());
    let (backend, _) = crate::usage::split_model(&model);
    let mut overlimit = String::new();
    let mut model = model;
    match crate::usage::evaluate_budgets(
        &st.db,
        &st.cfg.pricing,
        &backend,
        &actor_id,
        &channel,
        !role_seat,
        master_http(&st.cfg).is_none() || matches!(st.cfg.node.mode, NodeMode::Master),
    )
    .await
    {
        Ok(crate::usage::BudgetAction::Block) => {
            let _ = tx
                .send(StreamEvent::Delta {
                    text: "[ERROR] usage budget blocked this call".into(),
                    model: model.clone(),
                })
                .await;
            return false;
        }
        Ok(crate::usage::BudgetAction::Downgrade(fallback)) => {
            overlimit = "downgrade".into();
            model = fallback;
        }
        Ok(crate::usage::BudgetAction::Warn) => overlimit = "warn".into(),
        _ => {}
    }
    let (local_tx, mut local_rx) = tokio::sync::mpsc::channel::<StreamEvent>(32);
    let forward = tx.clone();
    let label = model.clone();
    let acc = Arc::new(Mutex::new(String::new()));
    let acc_pump = acc.clone();
    let thought_acc = Arc::new(Mutex::new(String::new()));
    let thought_pump = thought_acc.clone();
    let calls_slot = Arc::new(Mutex::new(Vec::<crate::tools::ToolCall>::new()));
    let calls_pump = calls_slot.clone();
    let offered_slot = Arc::new(AtomicBool::new(false));
    let offered_pump = offered_slot.clone();
    let progress = st.last_token_ms.clone();
    let pulse_st = st.clone();
    let pulse_channel = channel.clone();
    let pulse_thread = thread.clone();
    let meter_slot = Arc::new(Mutex::new(None::<crate::pulse::Usage>));
    let meter_pump = meter_slot.clone();
    let pump = tokio::spawn(async move {
        let (fwd_tx, mut fwd_rx) = tokio::sync::mpsc::unbounded_channel::<StreamEvent>();
        let forward_task = {
            let forward = forward.clone();
            let label = label.clone();
            tokio::spawn(async move {
                while let Some(ev) = fwd_rx.recv().await {
                    let _ = forward.send(stamp(ev, &label)).await;
                }
            })
        };
        while let Some(ev) = local_rx.recv().await {
            match &ev {
                StreamEvent::Delta { text, .. } => {
                    if let Ok(mut guard) = acc_pump.lock() {
                        guard.push_str(text);
                    }
                    if !text.is_empty() {
                        progress.store(now_ms(), Ordering::Relaxed);
                    }
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            if !text.is_empty() {
                                pulse.saw_token = true;
                            }
                            push_cap(&mut pulse.text, text);
                            pulse.out_tokens = crate::pulse::estimate_tokens(&pulse.text);
                            pulse.stage = "GENERATING".into();
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Thought { text, .. } => {
                    if !text.is_empty() {
                        progress.store(now_ms(), Ordering::Relaxed);
                        if let Ok(mut guard) = thought_pump.lock() {
                            push_thought(&mut guard, text);
                        }
                    }
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            push_cap(&mut pulse.thought, text);
                            pulse.think_tokens = crate::pulse::estimate_tokens(&pulse.thought);
                            pulse.stage = "THINKING".into();
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Status { text, .. }
                    if text.contains("TOOL")
                        || text.contains("tool step")
                        || text.contains("read")
                        || text.contains("grep")
                        || text.contains("Search") =>
                {
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            pulse.stage = "TOOL".into();
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Meter {
                    prompt_tokens,
                    completion_tokens,
                    thought_tokens,
                    cached_tokens,
                    prompt_eval_ns,
                    eval_ns,
                    ..
                } => {
                    let usage = crate::pulse::Usage {
                        prompt_tokens: *prompt_tokens,
                        completion_tokens: *completion_tokens,
                        thought_tokens: *thought_tokens,
                        cached_tokens: *cached_tokens,
                        prompt_eval_ns: *prompt_eval_ns,
                        eval_ns: *eval_ns,
                    };
                    if let Ok(mut guard) = meter_pump.lock() {
                        *guard = Some(usage.clone());
                    }
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            if usage.prompt_tokens > 0 {
                                pulse.sys_tokens = usage.prompt_tokens.saturating_sub(
                                    pulse.history_tokens.saturating_add(pulse.last_tokens),
                                );
                                if pulse.sys_tokens == 0 {
                                    pulse.sys_tokens = usage.prompt_tokens;
                                }
                            }
                            if usage.thought_tokens > 0 {
                                pulse.think_tokens = usage.thought_tokens;
                            }
                            if usage.completion_tokens > 0 {
                                pulse.out_tokens =
                                    usage.completion_tokens.saturating_sub(usage.thought_tokens);
                            }
                            pulse.prefill_tps = crate::pulse::tokens_per_sec(
                                usage.prompt_tokens,
                                usage.prompt_eval_ns,
                            );
                            pulse.gen_tps = crate::pulse::tokens_per_sec(
                                usage.completion_tokens,
                                usage.eval_ns,
                            );
                            pulse.cache_hit = usage.cache_hit_pct();
                            pulse.stream_usage = true;
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Tool { text, .. } => {
                    if !text.is_empty() {
                        progress.store(now_ms(), Ordering::Relaxed);
                    }
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            if !text.is_empty() {
                                pulse.saw_token = true;
                            }
                            if !pulse.stream_usage {
                                pulse.out_tokens = pulse
                                    .out_tokens
                                    .saturating_add(crate::pulse::estimate_tokens(text));
                            }
                            pulse.stage = "TOOL".into();
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Calls { calls, .. } => {
                    if let Ok(mut guard) = calls_pump.lock() {
                        *guard = calls.clone();
                    }
                    progress.store(now_ms(), Ordering::Relaxed);
                    pulse_st
                        .pulse
                        .touch(&pulse_channel, &pulse_thread, |pulse| {
                            pulse.stage = "TOOL".into();
                            pulse.updated_ms = now_ms();
                        });
                }
                StreamEvent::Offer { tools, .. } => {
                    offered_pump.store(*tools, Ordering::Relaxed);
                    continue;
                }
                _ => {}
            }
            let _ = fwd_tx.send(ev);
        }
        drop(fwd_tx);
        let _ = forward_task.await;
    });
    let started = now_ms();
    let knobs = crate::tools::knobs_for(&st.cfg, &model);
    let (window, _, max_tokens) = chat_window(&st, &model).await;
    let prompt = crate::tools::prompt_chars(window, max_tokens);
    let history_chars: usize = turns.iter().map(|turn| turn.text.chars().count()).sum();
    let flight = crate::tools::flight_chars(prompt, &ctx, history_chars, knobs.turn_char_budget);
    if (flight as usize) < knobs.read_max_chars as usize {
        let room = (prompt as usize)
            .saturating_sub(history_chars)
            .saturating_sub(knobs.read_max_chars as usize);
        ctx = crate::tools::shrink_to(&ctx, room.max(1));
    }
    let poll_stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let poll_task = spawn_status_poll(
        st.clone(),
        model.clone(),
        channel.clone(),
        thread.clone(),
        poll_stop.clone(),
    );
    note_prompt(
        &st,
        &channel,
        &thread,
        &model,
        &ctx,
        &turns,
        effort.as_deref().unwrap_or(""),
        round_no,
        &role_name,
    )
    .await;
    let mut cancelled = false;
    let mut failed = false;
    let mut reply = String::new();
    let mut used = String::new();
    let mut last_pages = String::new();
    let mut lookup_stopped = false;
    let mut tool_rounds = 0u32;
    let early = ticket.take_steers();
    if !early.is_empty() {
        let note = early.join("\n");
        let _ = store_message(
            &st,
            SessionMessage {
                channel_id: channel.clone(),
                thread_id: thread.clone(),
                seq: 0,
                author: "user".into(),
                content: note.clone(),
                created_at_ms: 0,
            },
            sync_hub,
            r#"{"actions":["steer"]}"#,
        )
        .await;
        let _ = local_tx
            .send(StreamEvent::Status {
                text: "Applying the clarification...".into(),
                model: String::new(),
            })
            .await;
        turns.push(ChatTurn {
            role: "user".into(),
            text: format!("Clarification, same context:\n{note}"),
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        });
    }
    let attempt_key = crate::journal::attempt_id(
        &st.cfg.node.id,
        &channel,
        &thread,
        &model,
        round_no,
        attempt_no,
    );
    let journal_scope = crate::journal::scope_key(&channel, &thread, round_no, &role_name);
    let journal_channel = channel.clone();
    let journal_thread = thread.clone();
    let _ = crate::journal::claim(
        &st.db,
        &crate::journal::Claim {
            attempt_id: attempt_key.clone(),
            channel_id: journal_channel,
            thread_id: journal_thread,
            model: model.clone(),
            role: role_name.clone(),
            round_no: round_no as i64,
            attempt_no: attempt_no as i64,
            sync_hub,
            lease_until_ms: now_ms() + crate::journal::FRESH_MS,
        },
        now_ms(),
    )
    .await;
    let session = session_for_turn(&st, &channel, &model, &role_name, role_seat, ui_tools).await;
    match round_or_shrink(
        &st,
        &model,
        &ctx,
        &mut turns,
        &local_tx,
        &mut ticket,
        audit,
        think,
        effort.as_deref(),
        flight,
        None,
        &session,
    )
    .await
    {
        Round::Text(text, author) => {
            reply = text;
            used = author;
            let first_calls = wait_for_calls(&calls_slot, &reply).await;
            if reply.trim().is_empty() && first_calls.is_empty() {
                warn!(
                    model = %model,
                    channel = %channel,
                    thread = %thread,
                    "chat stored an empty reply"
                );
                reply = "[ERROR] empty reply".into();
                failed = true;
            } else if first_calls
                .iter()
                .any(|call| crate::tools::call_to_lookup(call).is_none())
            {
                warn!(
                    model = %model,
                    channel = %channel,
                    thread = %thread,
                    calls = first_calls.len(),
                    "chat kept an incomplete tool call for retry"
                );
            }
        }
        Round::Cancelled => cancelled = true,
        Round::Failed(err) => {
            warn!(
                model = %model,
                channel = %channel,
                thread = %thread,
                error = %err,
                "chat round failed"
            );
            reply = if err.starts_with("[ERROR]") {
                err
            } else {
                format!("[ERROR] {err}")
            };
            used = model.clone();
            failed = true;
            let seen = acc.lock().map(|g| g.contains("[ERROR]")).unwrap_or(false);
            if !seen {
                let _ = local_tx
                    .send(StreamEvent::Delta {
                        text: reply.clone(),
                        model: model.clone(),
                    })
                    .await;
            }
        }
    }
    let mut pending: Vec<tokio::task::JoinHandle<String>> = Vec::new();
    if !cancelled && !failed {
        let mut loop_turns = turns.clone();
        let mut repo_entries: Option<Vec<ContextEntry>> = None;
        let mut extras = 0;
        let mut empty_followups = 0;
        let mut steers_applied = 0;
        let mut auto_steps = 0u32;
        let auto_max = st.cfg.git.auto_max_steps.max(1);
        let mut auto_sandbox: Option<(std::path::PathBuf, std::path::PathBuf, String)> = None;
        if auto_apply_enabled(&st, &channel).await
            && !patch_audit_live_active(&st, &channel, &thread)
        {
            let is_pub = channel_is_public(&st, &channel).await;
            if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, &channel, is_pub) {
                if let Ok((wt, branch)) =
                    crate::sandbox::prepare_agent_branch(&st.cfg, &repo, &channel, &thread)
                {
                    let key = setting_key("br", &format!("{channel}\n{thread}"));
                    let _ = st.db.set_setting(&key, &branch).await;
                    auto_sandbox = Some((repo, wt, branch));
                }
            }
        }
        let mut ledger = crate::tools::ToolLedger::default();
        let mut native_calls = wait_for_calls(&calls_slot, &reply).await;
        let tools_on = st.cfg.allow_tools_for(&model) && knobs.protocol != "off";
        while extras < knobs.rounds_max {
            if *ticket.cancel.borrow() {
                cancelled = true;
                break;
            }
            let notes = ticket.take_steers();
            let (clean, mut tools) = if !native_calls.is_empty() {
                let mapped: Vec<_> = native_calls
                    .iter()
                    .filter(|call| {
                        crate::tools::classify_call(call, &session)
                            == crate::tools::CallIssue::Ready
                    })
                    .filter_map(crate::tools::call_to_lookup)
                    .collect();
                (reply.clone(), mapped)
            } else if tools_on {
                crate::browse::take_requests(&reply)
            } else {
                (reply.clone(), Vec::new())
            };
            let native_retry = !native_calls.is_empty()
                && native_calls.iter().any(|call| {
                    crate::tools::classify_call(call, &session) != crate::tools::CallIssue::Ready
                });
            if !notes.is_empty() && steers_applied < 4 {
                steers_applied += 1;
                extras += 1;
                let note = notes.join("\n");
                let _ = store_message(
                    &st,
                    SessionMessage {
                        channel_id: channel.clone(),
                        thread_id: thread.clone(),
                        seq: 0,
                        author: "user".into(),
                        content: note.clone(),
                        created_at_ms: 0,
                    },
                    sync_hub,
                    r#"{"actions":["steer"]}"#,
                )
                .await;
                let _ = local_tx
                    .send(StreamEvent::Status {
                        text: "Applying the clarification...".into(),
                        model: String::new(),
                    })
                    .await;
                loop_turns.push(ChatTurn {
                    role: "assistant".into(),
                    text: clean,
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
                loop_turns.push(ChatTurn {
                    role: "user".into(),
                    text: format!("Clarification, same context:\n{note}"),
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
                match round_or_shrink(
                    &st,
                    &model,
                    &ctx,
                    &mut loop_turns,
                    &local_tx,
                    &mut ticket,
                    None,
                    think,
                    effort.as_deref(),
                    flight,
                    None,
                    &session,
                )
                .await
                {
                    Round::Text(text, author) => {
                        reply = text;
                        used = author;
                        native_calls = calls_slot
                            .lock()
                            .ok()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                    }
                    Round::Cancelled => {
                        cancelled = true;
                        break;
                    }
                    Round::Failed(err) => {
                        reply = format!("{reply}\n\n[clarification failed: {err}]");
                        break;
                    }
                }
                continue;
            }
            let visible_reply = crate::roles::strip_think(&reply);
            if tools.is_empty()
                && !native_retry
                && extras > 0
                && extras < knobs.rounds_max
                && empty_followups < 1
                && visible_reply.trim().is_empty()
            {
                empty_followups += 1;
                extras += 1;
                warn!(
                    model = %model,
                    channel = %channel,
                    thread = %thread,
                    extras,
                    "chat continued after a tool round whose reply had no visible answer"
                );
                loop_turns.push(ChatTurn::plain(
                    "user",
                    "The previous reply had no visible answer after the tool results. Write the finished answer from those results, or emit the next tool request. Do not stop on the tool trace.",
                ));
                match round_or_shrink(
                    &st,
                    &model,
                    &ctx,
                    &mut loop_turns,
                    &local_tx,
                    &mut ticket,
                    None,
                    think,
                    effort.as_deref(),
                    flight,
                    None,
                    &session,
                )
                .await
                {
                    Round::Text(text, author) => {
                        reply = text;
                        used = author;
                        native_calls = wait_for_calls(&calls_slot, &reply).await;
                        continue;
                    }
                    Round::Cancelled => {
                        cancelled = true;
                        break;
                    }
                    Round::Failed(err) => {
                        reply = format!("[tool lookup failed: {err}]");
                        break;
                    }
                }
            }
            if tools.is_empty()
                && !native_retry
                && extras > 0
                && extras < knobs.rounds_max
                && crate::browse::answer_continues_lookup(&reply)
            {
                extras += 1;
                let (clean, _) = crate::browse::take_requests(&reply);
                warn!(
                    model = %model,
                    channel = %channel,
                    thread = %thread,
                    extras,
                    "chat continued after a reply that promised more lookups"
                );
                loop_turns.push(ChatTurn {
                    role: "assistant".into(),
                    text: clean.clone(),
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
                loop_turns.push(ChatTurn {
                    role: "user".into(),
                    text: "The previous reply stopped before the audit finished. Emit the next read or grep requests for files you still need. Do not answer with only a continuation sentence.".into(),
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
                match round_or_shrink(
                    &st,
                    &model,
                    &ctx,
                    &mut loop_turns,
                    &local_tx,
                    &mut ticket,
                    None,
                    think,
                    effort.as_deref(),
                    flight,
                    None,
                    &session,
                )
                .await
                {
                    Round::Text(text, author) => {
                        reply = text;
                        used = author;
                        native_calls = wait_for_calls(&calls_slot, &reply).await;
                        continue;
                    }
                    Round::Cancelled => {
                        cancelled = true;
                        break;
                    }
                    Round::Failed(err) => {
                        reply = format!("{clean}\n\n[tool lookup failed: {err}]");
                        break;
                    }
                }
            }
            if tools.is_empty() && !native_retry {
                if let Some((ref repo, ref wt, ref branch)) = auto_sandbox {
                    let patch = crate::roles::compact_reply(&reply).patch;
                    if !patch.trim().is_empty() && auto_steps < auto_max {
                        auto_steps += 1;
                        let _ = local_tx
                            .send(StreamEvent::Status {
                                text: format!(
                                    "Auto-applying patch in `{branch}` (step {auto_steps}/{auto_max})..."
                                ),
                                model: String::new(),
                            })
                            .await;
                        let msg = format!("xmesh({thread}): auto step {auto_steps}");
                        match crate::executor::auto_step_in_sandbox(
                            wt,
                            &patch,
                            &st.cfg.git.verify_command,
                            &msg,
                        )
                        .await
                        {
                            Ok(outcome) if outcome.verified => {
                                let _ = local_tx
                                    .send(StreamEvent::Status {
                                        text: outcome.feedback.clone(),
                                        model: String::new(),
                                    })
                                    .await;
                                let summary = crate::sandbox::compare(repo, "HEAD", branch)
                                    .unwrap_or_default();
                                reply.push_str(&format!(
                                    "\n\n---\n**Merge candidate branch:** `{branch}` (commit `{}`)\n```diff\n{}\n```",
                                    outcome.commit_sha,
                                    summary.chars().take(12_000).collect::<String>()
                                ));
                                break;
                            }
                            Ok(outcome) => {
                                let _ = local_tx
                                    .send(StreamEvent::Status {
                                        text: outcome.feedback.clone(),
                                        model: String::new(),
                                    })
                                    .await;
                                loop_turns.push(ChatTurn {
                                    role: "assistant".into(),
                                    text: clean,
                                    attachments: vec![],
                                    tool_calls: vec![],
                                    tool_call_id: String::new(),
                                });
                                loop_turns.push(ChatTurn {
                                    role: "user".into(),
                                    text: outcome.feedback,
                                    attachments: vec![],
                                    tool_calls: vec![],
                                    tool_call_id: String::new(),
                                });
                                match round_or_shrink(
                                    &st,
                                    &model,
                                    &ctx,
                                    &mut loop_turns,
                                    &local_tx,
                                    &mut ticket,
                                    None,
                                    think,
                                    effort.as_deref(),
                                    flight,
                                    None,
                                    &session,
                                )
                                .await
                                {
                                    Round::Text(text, author) => {
                                        reply = text;
                                        used = author;
                                        continue;
                                    }
                                    Round::Cancelled => {
                                        cancelled = true;
                                        break;
                                    }
                                    Round::Failed(err) => {
                                        reply = format!("{reply} [auto-verify failed: {err}]");
                                        break;
                                    }
                                }
                            }
                            Err(err) => {
                                reply.push_str(&format!("[auto-apply sandbox error: {err}]"));
                                break;
                            }
                        }
                    }
                }
                if failed || extras > 0 {
                    break;
                }
                let question = loop_turns
                    .iter()
                    .rev()
                    .find(|turn| crate::models::is_human_role(&turn.role))
                    .map(|turn| turn.text.clone())
                    .unwrap_or_default();
                match crate::browse::forced_lookup(&question, &reply) {
                    Some(lookup) => tools.push(lookup),
                    None => break,
                }
            }
            extras += 1;
            if !native_calls.is_empty() {
                if let Some((provider, bare)) = model.split_once('/') {
                    st.models
                        .tools
                        .put(provider, bare, "openai", crate::tools::ToolMode::Native);
                }
            } else if tools_on && knobs.protocol != "fence" && offered_slot.load(Ordering::Relaxed)
            {
                if let Some((provider, bare)) = model.split_once('/') {
                    st.models
                        .tools
                        .put(provider, bare, "openai", crate::tools::ToolMode::Fence);
                }
            }
            let _ = local_tx
                .send(StreamEvent::Status {
                    text: format!("tool step {extras}/{}", knobs.rounds_max),
                    model: String::new(),
                })
                .await;
            let (agents, rest): (Vec<_>, Vec<_>) =
                tools.into_iter().partition(|tool| tool.kind == "agent");
            let (branches, rest): (Vec<_>, Vec<_>) =
                rest.into_iter().partition(|tool| tool.kind == "branch");
            let status_label = if !agents.is_empty() {
                "Asking a sub-agent...".into()
            } else {
                match rest.first() {
                    Some(tool) if tool.kind == "read" => format!("Reading {}...", tool.query),
                    Some(tool) if tool.kind == "grep" || tool.kind == "symbol" => {
                        format!("Searching repo for `{}`...", tool.query)
                    }
                    _ => "Fetching the web...".into(),
                }
            };
            let _ = local_tx
                .send(StreamEvent::Status {
                    text: status_label,
                    model: String::new(),
                })
                .await;
            if rest.iter().any(|t| t.kind == "read" || t.kind == "grep") && repo_entries.is_none() {
                let (entries, _) = collect_channel_entries(&st, &channel).await;
                repo_entries = Some(entries);
            }
            let tree_oid = pin_round_tree(&st, &channel, &thread).await;
            let mut pages = String::new();
            if !tree_oid.is_empty() {
                pages.push_str(&format!("tree {tree_oid}\n"));
            }
            for branch in &branches {
                if *ticket.cancel.borrow() {
                    cancelled = true;
                    break;
                }
                pages.push_str(&bind_branch(&st, &channel, &thread, &branch.query).await);
                pages.push('\n');
            }
            if cancelled {
                break;
            }
            if !rest.is_empty() {
                let (found, stop) = run_lookups(
                    &st,
                    &channel,
                    &thread,
                    repo_entries.as_deref().unwrap_or(&[]),
                    &rest,
                    knobs.calls_per_round as usize,
                    knobs.local_timeout,
                    knobs.remote_timeout,
                    knobs.read_max_chars as usize,
                    &mut ledger,
                    &tree_oid,
                    &ticket.cancel,
                    &session,
                    &role_name,
                )
                .await;
                pages.push_str(&found);
                if stop {
                    cancelled = true;
                    break;
                }
            }
            for agent in agents.into_iter().take(2) {
                if *ticket.cancel.borrow() {
                    cancelled = true;
                    break;
                }
                if !st.cfg.models.sub_agents {
                    pages.push_str("\n### agent\nsub-agents are disabled\n");
                    continue;
                }
                let Some((child_model, task)) = crate::orchestrate::parse_agent_task(&agent.query)
                else {
                    pages.push_str("\n### agent\nmalformed agent fence\n");
                    continue;
                };
                let board = collect_board(&st).await;
                let host = match crate::orchestrate::admit(
                    &st.cfg.node.id,
                    st.local_inflight.load(Ordering::Relaxed),
                    st.cfg.models.max_inflight.max(1),
                    &child_model,
                    &board,
                    now_ms(),
                ) {
                    Ok(host) => host,
                    Err(reason) => {
                        pages.push_str(&format!("\n### agent {child_model}\nrejected: {reason}\n"));
                        continue;
                    }
                };
                let child = open_flight(&st, &channel, &thread, &thread, &child_model);
                let mut job = tokio::spawn(execute_delegate(
                    st.clone(),
                    tx.clone(),
                    channel.clone(),
                    thread.clone(),
                    sync_hub,
                    child_model.clone(),
                    task,
                    host.clone(),
                    child,
                ));
                tokio::select! {
                    biased;
                    _ = ticket.until_cancelled() => {
                        pending.push(job);
                        cancelled = true;
                        break;
                    }
                    out = &mut job => {
                        let text = out.unwrap_or_else(|_| "delegate task failed".into());
                        pages.push_str(&format!("\n### agent {child_model} on {host}\n{text}\n"));
                        let lines = text.lines().count();
                        let status = if text.contains("[ERROR]") || text.contains("[cancelled]") {
                            "failed"
                        } else {
                            "ok"
                        };
                        if status == "failed" {
                            warn!(
                                channel = %channel,
                                thread = %thread,
                                model = %child_model,
                                host = %host,
                                lines,
                                "sub-agent reply failed"
                            );
                        }
                        st.events.emit(
                            "subagent.completed",
                            serde_json::json!({
                                "channel": channel,
                                "thread": thread,
                                "model": format!("{host}/{child_model}"),
                                "lines": lines,
                                "status": status,
                                "reply": text,
                            }),
                        );
                        let _ = store_message(
                            &st,
                            SessionMessage {
                                channel_id: channel.clone(),
                                thread_id: thread.clone(),
                                seq: 0,
                                author: "system".into(),
                                content: format!(
                                    "subagent.completed {host}/{child_model} · {lines} lines · {status}\n\n{text}"
                                ),
                                created_at_ms: 0,
                            },
                            sync_hub,
                            r#"{"actions":["subagent.completed"]}"#,
                        )
                        .await;
                    }
                }
            }
            if cancelled {
                break;
            }
            if !native_calls.is_empty() {
                loop_turns.push(ChatTurn {
                    role: "assistant".into(),
                    text: clean.clone(),
                    attachments: vec![],
                    tool_calls: native_calls.clone(),
                    tool_call_id: String::new(),
                });
                let (tree, bodies) = native_tool_bodies(&pages);
                let mut ready_idx = 0usize;
                for call in &native_calls {
                    let body = match crate::tools::classify_call(call, &session) {
                        crate::tools::CallIssue::Ready => {
                            let text = native_tool_result(
                                tree.as_deref(),
                                bodies.get(ready_idx).map(String::as_str),
                            );
                            ready_idx = ready_idx.saturating_add(1);
                            text
                        }
                        crate::tools::CallIssue::Malformed => {
                            crate::tools::malformed_body(&call.name)
                        }
                        crate::tools::CallIssue::Unavailable(reason) => {
                            crate::tools::unavailable_body(
                                crate::tools::canonical_name(&call.name),
                                &reason,
                                &session,
                            )
                        }
                    };
                    loop_turns.push(ChatTurn {
                        role: "tool".into(),
                        text: body,
                        attachments: vec![],
                        tool_calls: vec![],
                        tool_call_id: call.id.clone(),
                    });
                }
                crate::tools::evict_flight(&mut loop_turns, flight as usize);
                if extras >= 2 {
                    loop_turns.push(ChatTurn::plain(
                        "user",
                        "If a specific unread file is still required, request it. Otherwise write the finished answer from the results already in this thread.",
                    ));
                }
            } else {
                loop_turns.push(ChatTurn {
                    role: "assistant".into(),
                    text: clean.clone(),
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
                let mut follow = format!("Tool results:\n{pages}");
                if extras >= 2 || crate::browse::answer_is_stub(&reply) {
                    follow.push_str(
                        "\nWrite one diff from these results. Do not request more files.\n",
                    );
                }
                loop_turns.push(ChatTurn {
                    role: "user".into(),
                    text: follow,
                    attachments: vec![],
                    tool_calls: vec![],
                    tool_call_id: String::new(),
                });
            }
            if last_pages.trim().is_empty() || lookup_pages_have_fresh_body(&pages) {
                last_pages = pages.clone();
            }
            if let Ok(mut guard) = calls_slot.lock() {
                guard.clear();
            }
            note_prompt(
                &st,
                &channel,
                &thread,
                &model,
                &ctx,
                &loop_turns,
                effort.as_deref().unwrap_or(""),
                round_no,
                "",
            )
            .await;
            match round_or_shrink(
                &st,
                &model,
                &ctx,
                &mut loop_turns,
                &local_tx,
                &mut ticket,
                None,
                think,
                effort.as_deref(),
                flight,
                None,
                &session,
            )
            .await
            {
                Round::Text(text, author) => {
                    reply = text;
                    used = author;
                    native_calls = wait_for_calls(&calls_slot, &reply).await;
                    if extras >= knobs.rounds_max
                        && crate::browse::answer_unfinished_lookup(&reply, !native_calls.is_empty())
                    {
                        warn!(
                            model = %model,
                            channel = %channel,
                            thread = %thread,
                            extras,
                            native_calls = native_calls.len(),
                            "chat stopped lookups after the round cap"
                        );
                        lookup_stopped = true;
                        native_calls.clear();
                    }
                }
                Round::Cancelled => {
                    cancelled = true;
                    break;
                }
                Round::Failed(err) => {
                    warn!(
                        model = %model,
                        channel = %channel,
                        thread = %thread,
                        error = %err,
                        "tool follow-up round failed"
                    );
                    reply = format!("{clean}\n\n[tool lookup failed: {err}]");
                    if lookup_pages_have_fresh_body(&pages) {
                        reply.push_str("\n\nTool results:\n");
                        reply.push_str(&pages.chars().take(12_000).collect::<String>());
                    }
                    break;
                }
            }
        }
        if !lookup_stopped
            && extras >= knobs.rounds_max
            && crate::browse::answer_unfinished_lookup(&reply, !native_calls.is_empty())
        {
            lookup_stopped = true;
        }
        if lookup_stopped && !cancelled && !failed {
            warn!(
                model = %model,
                channel = %channel,
                thread = %thread,
                extras,
                "chat asking for a final answer after the round cap"
            );
            if crate::browse::answer_continues_lookup(&reply) {
                let (clean, _) = crate::browse::take_requests(&reply);
                loop_turns.push(ChatTurn::plain("assistant", clean));
            }
            let mut finish = String::from(
                "The lookup budget for this turn is finished. Write the finished answer from the tool results already in this thread. Do not request more files. Do not reply with only a continuation sentence.",
            );
            if lookup_pages_have_fresh_body(&last_pages) {
                finish.push_str("\n\nTool results:\n");
                finish.push_str(&last_pages.chars().take(12_000).collect::<String>());
            }
            loop_turns.push(ChatTurn::plain("user", finish));
            if let Ok(mut guard) = calls_slot.lock() {
                guard.clear();
            }
            let _ = local_tx
                .send(StreamEvent::Status {
                    text: "Writing the answer from the lookups already done...".into(),
                    model: String::new(),
                })
                .await;
            match round_or_shrink(
                &st,
                &model,
                &ctx,
                &mut loop_turns,
                &local_tx,
                &mut ticket,
                None,
                think,
                effort.as_deref(),
                flight,
                Some(false),
                &session,
            )
            .await
            {
                Round::Text(text, author) => {
                    reply = text;
                    used = author;
                    native_calls = wait_for_calls(&calls_slot, &reply).await;
                    let (clean, _) = crate::browse::take_requests(&reply);
                    if !clean.trim().is_empty() && !crate::browse::answer_continues_lookup(&clean) {
                        lookup_stopped = false;
                    }
                    native_calls.clear();
                }
                Round::Cancelled => cancelled = true,
                Round::Failed(err) => {
                    warn!(
                        model = %model,
                        channel = %channel,
                        thread = %thread,
                        error = %err,
                        "final answer after the round cap failed"
                    );
                }
            }
        }
        tool_rounds = extras;
    }
    poll_stop.store(true, Ordering::Relaxed);
    if let Some(task) = poll_task {
        let _ = task.await;
    }
    drop(local_tx);
    let _ = pump.await;
    let meter = meter_slot.lock().ok().and_then(|guard| guard.clone());
    let prompt_chars: usize = turns.iter().map(|turn| turn.text.chars().count()).sum();
    let reply_chars = reply.chars().count();
    let counts = crate::usage::counts_or_estimate(
        meter.as_ref().map(|u| u.prompt_tokens as u64).unwrap_or(0),
        meter.as_ref().map(|u| u.cached_tokens as u64).unwrap_or(0),
        meter
            .as_ref()
            .map(|u| u.completion_tokens as u64)
            .unwrap_or(0),
        prompt_chars,
        reply_chars,
    );
    let (backend, model_name) = crate::usage::split_model(&used_or_model(&used, &model));
    let cost = crate::usage::cost_usd_micros(&st.cfg.pricing, &backend, &model_name, &counts);
    st.usage.record(crate::usage::UsageEvent {
        event_uuid: crate::usage::fresh_id(),
        ts_utc: crate::usage::now_utc(),
        node_id: st.cfg.node.id.clone(),
        actor_id: actor_id.clone(),
        channel_id: channel.clone(),
        thread_id: thread.clone(),
        project: channel.clone(),
        seat: if role_name.is_empty() {
            "chat".into()
        } else {
            role_name.clone()
        },
        backend,
        model: model_name,
        turn_id: round_no as i64,
        tool_round: attempt_no as i32,
        prompt_tokens: counts.prompt_tokens,
        cached_prefill_tokens: counts.cached_prefill_tokens,
        completion_tokens: counts.completion_tokens,
        total_tokens: counts
            .prompt_tokens
            .saturating_add(counts.completion_tokens),
        is_estimated: counts.estimated,
        cost_usd_micros: cost,
        overlimit_action: overlimit,
    });
    let streamed = acc.lock().ok().map(|g| g.clone()).unwrap_or_default();
    let mut final_text = {
        let (clean, _) = crate::browse::take_requests(&reply);
        if clean.trim().is_empty() {
            reply
        } else {
            clean
        }
    };
    let trace = tool_trace(&last_pages);
    if lookup_stopped {
        final_text = if trace.is_empty() {
            "[lookup stopped]".into()
        } else {
            format!("{trace}\n\n[lookup stopped]")
        };
    } else {
        if final_text.trim().is_empty() && !last_pages.trim().is_empty() {
            final_text = format!(
                "Tool results:\n{}",
                last_pages.chars().take(12_000).collect::<String>()
            );
        }
        if !trace.is_empty() && !final_text.contains(&trace) {
            final_text = format!("{trace}\n\n{final_text}");
        }
        final_text = crate::roles::strip_think(&final_text);
        let visible = final_text.trim();
        let only_trace = !trace.is_empty() && (visible.is_empty() || visible == trace.trim());
        if only_trace && !last_pages.trim().is_empty() {
            final_text = format!(
                "{trace}\n\nTool results:\n{}",
                last_pages.chars().take(12_000).collect::<String>()
            );
        } else if crate::browse::answer_is_stub(&final_text) && !last_pages.trim().is_empty() {
            let shown: String = last_pages.chars().take(12_000).collect();
            final_text =
                format!("Opened files, but the model did not write a diff yet.\n\n{shown}");
        }
    }
    if cancelled {
        let partial = if streamed.trim().is_empty() {
            final_text.clone()
        } else {
            streamed.clone()
        };
        final_text = if partial.trim().is_empty() {
            "[cancelled]".into()
        } else if partial.contains("[cancelled]") {
            partial
        } else {
            format!("{partial}\n\n[cancelled]")
        };
        final_text = crate::roles::strip_think(&final_text);
        let _ = tx
            .send(StreamEvent::Status {
                text: "cancelled".into(),
                model: model.clone(),
            })
            .await;
    }
    for job in pending {
        let _ = job.await;
    }
    let author = if used.is_empty() { model.clone() } else { used };
    let finished = now_ms();
    let captured = thought_acc
        .lock()
        .ok()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let thought = stored_thought(&streamed, &captured);
    let duration_ms = finished.saturating_sub(started);
    let provider_id = model.split_once('/').map(|(id, _)| id).unwrap_or("");
    let idle_timeout_s = st
        .cfg
        .models
        .providers
        .iter()
        .find(|provider| provider.id == provider_id)
        .map(|provider| provider.timeout_secs)
        .unwrap_or(300)
        .max(1);
    let prompt_tokens = meter.as_ref().map(|u| u.prompt_tokens).unwrap_or(0);
    let completion_tokens = meter.as_ref().map(|u| u.completion_tokens).unwrap_or(0);
    if failed && final_text.contains("empty reply") {
        let explained = reply_stop(&StopFacts {
            model: &author,
            failed: true,
            cancelled,
            lookup_stopped,
            tool_rounds,
            visible: "",
            thought: &thought,
            error: &final_text,
            lookups: &last_pages,
            duration_ms,
            idle_timeout_s,
            prompt_tokens,
            completion_tokens,
        });
        if let Some(text) = explained.get("detail").and_then(|v| v.as_str()) {
            final_text = format!("[ERROR] {author} returned an empty reply. {text}");
        }
    }
    if cancelled {
        let _ = crate::journal::mark_stale(&st.db, &attempt_key, finished).await;
    } else {
        let _ = crate::journal::finish(&st.db, &attempt_key, &author, &final_text, finished).await;
    }
    let stop = reply_stop(&StopFacts {
        model: &author,
        failed,
        cancelled,
        lookup_stopped,
        tool_rounds,
        visible: &final_text,
        thought: &thought,
        error: if failed { final_text.as_str() } else { "" },
        lookups: &last_pages,
        duration_ms,
        idle_timeout_s,
        prompt_tokens,
        completion_tokens,
    });
    let stop_detail = stop
        .get("detail")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let stop_reason = stop
        .get("reason")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let error_text = if failed {
        final_text.clone()
    } else if stop_reason == "tool_trace_only" || stop_reason == "lookup_cap" {
        stop_detail.clone()
    } else {
        String::new()
    };
    let mut detail_value = serde_json::json!({
        "started_at_ms": started,
        "finished_at_ms": finished,
        "model": author,
        "raw": final_text,
        "processed": final_text,
        "cancelled": cancelled,
        "error": error_text,
        "stop": stop,
        "actions": ["chat"]
    });
    if !thought.trim().is_empty() {
        detail_value["thought"] = serde_json::Value::String(thought);
    }
    let detail = detail_value.to_string();
    let stored = store_message(
        &st,
        SessionMessage {
            channel_id: channel.clone(),
            thread_id: thread.clone(),
            seq: 0,
            author: author.clone(),
            content: final_text,
            created_at_ms: 0,
        },
        sync_hub,
        &detail,
    )
    .await;
    if !cancelled {
        let _ = crate::journal::remember(
            &st.db,
            &journal_scope,
            &attempt_key,
            attempt_no as i64,
            stored.seq as i64,
        )
        .await;
        let _ = crate::journal::ack(&st.db, &attempt_key, now_ms()).await;
    }
    st.flights.end(ticket.id);
    st.pulse.touch(&channel, &thread, |pulse| {
        pulse.awaiting = false;
        pulse.stage = if cancelled {
            "cancelled".into()
        } else if failed {
            "error".into()
        } else {
            "done".into()
        };
        pulse.updated_ms = now_ms();
    });
    let last = left.fetch_sub(1, Ordering::SeqCst) == 1;
    let ok = !failed && !cancelled;
    if send_saved {
        let _ = tx
            .send(StreamEvent::Saved {
                seq: stored.seq,
                thread: reply_thread,
                model: author,
                last,
            })
            .await;
    }
    ok
}

pub fn should_delegate(
    local_is_coordinator: bool,
    coordinator_http: Option<&str>,
    public: bool,
    private_thread: bool,
) -> bool {
    !local_is_coordinator && coordinator_http.is_some() && public && !private_thread
}

type ChatSse =
    Sse<std::pin::Pin<Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send>>>;

async fn proxy_run_graph(
    st: &WebState,
    headers: &HeaderMap,
    req: ChatReq,
) -> Result<ChatSse, StatusCode> {
    let coordinator = resolved_coordinator(st).await;
    let Some(base) = coordinator_http(st, &coordinator).await else {
        return Err(StatusCode::BAD_GATEWAY);
    };
    let client = hub_client(&st.cfg, 7200);
    let url = format!("{}/api/internal/run-graph", base.trim_end_matches('/'));
    let mut req = req;
    if req.owner.trim().is_empty() {
        req.owner = display_name(st).await;
    }
    let payload = serde_json::to_vec(&req).map_err(|_| StatusCode::BAD_REQUEST)?;
    let ts = now_ms();
    let mut builder = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-xmesh-node", &st.cfg.node.id)
        .body(payload.clone());
    if let Some(key) = &st.node_key {
        let sig = crate::identity::sign(key, &st.cfg.node.id, ts, &payload);
        builder = builder
            .header("x-xmesh-ts", ts.to_string())
            .header("x-xmesh-sig", sig);
    }
    for name in [
        "x-xmesh-actor",
        "x-xmesh-actor-ts",
        "x-xmesh-actor-nonce",
        "x-xmesh-actor-sig",
    ] {
        if let Some(value) = headers.get(name) {
            builder = builder.header(name, value);
        }
    }
    let resp = builder.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !resp.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut resp = resp;
        let mut buf = String::new();
        let mut hold = crate::utf8::Utf8Hold::default();
        loop {
            let chunk = match resp.chunk().await {
                Ok(Some(bytes)) => bytes,
                _ => break,
            };
            buf.push_str(&hold.push(&chunk));
            while let Some(at) = buf.find("\n\n") {
                let frame = crate::text::until(&buf, at).to_string();
                buf.drain(..at + 2);
                let data = frame
                    .lines()
                    .find_map(|line| line.strip_prefix("data:"))
                    .map(str::trim)
                    .unwrap_or("");
                if data.is_empty() {
                    continue;
                }
                let event = Event::default().data(data);
                if tx.send(Ok(event)).await.is_err() {
                    return;
                }
            }
        }
        buf.push_str(&hold.finish());
        if !buf.trim().is_empty() {
            let data = buf
                .lines()
                .find_map(|line| line.strip_prefix("data:"))
                .map(str::trim)
                .unwrap_or("");
            if !data.is_empty() {
                let event = Event::default().data(data);
                let _ = tx.send(Ok(event)).await;
            }
        }
    });
    let stream: std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send>,
    > = Box::pin(ReceiverStream::new(rx));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn handle_run_graph(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<ChatSse, StatusCode> {
    let node = headers
        .get("x-xmesh-node")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !node.is_empty() && node != st.cfg.node.id {
        authorize(&st, &headers, &body)?;
    }
    let req: ChatReq = serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    handle_persistent_chat(State(st), headers, Json(req)).await
}

async fn actor_middleware(
    State(st): State<Arc<WebState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if req.headers().get("x-xmesh-actor").is_none() {
        return next.run(req).await;
    }
    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, 25 * 1024 * 1024).await {
        Ok(bytes) => bytes,
        Err(_) => return StatusCode::BAD_REQUEST.into_response(),
    };
    if !actor_request_ok(&st, &parts, &bytes).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    touch_operator(&st);
    next.run(axum::extract::Request::from_parts(
        parts,
        axum::body::Body::from(bytes),
    ))
    .await
}

async fn actor_request_ok(st: &WebState, parts: &axum::http::request::Parts, body: &[u8]) -> bool {
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string()
    };
    let actor_id = header("x-xmesh-actor");
    let ts_text = header("x-xmesh-actor-ts");
    let nonce = header("x-xmesh-actor-nonce");
    let sig = header("x-xmesh-actor-sig");
    if !crate::actor::headers_complete(&actor_id, &ts_text, &nonce, &sig) {
        return false;
    }
    let Ok(ts) = ts_text.parse::<i64>() else {
        return false;
    };
    if crate::actor::check_skew(ts, now_ms()).is_err() {
        return false;
    }
    let Ok(Some(row)) = st.db.get_actor(&actor_id).await else {
        return false;
    };
    if row.revoked || crate::actor::actor_id_for(&row.pubkey) != actor_id {
        return false;
    }
    let need = crate::actor::scope_needed(parts.method.as_str(), parts.uri.path());
    if !crate::actor::scopes_allow(&row.scopes, need) {
        return false;
    }
    let canonical = crate::actor::canonical(
        &actor_id,
        ts,
        &nonce,
        parts.method.as_str(),
        parts.uri.path(),
        body,
    );
    if crate::actor::verify(&row.pubkey, &canonical, &sig).is_err() {
        return false;
    }
    st.actor_nonces.accept(&nonce, now_ms())
}

pub async fn follow_hub_events(st: Arc<WebState>) {
    let Some(base) = master_http(&st.cfg).map(str::to_string) else {
        return;
    };
    loop {
        let client = hub_client(&st.cfg, 7200);
        let url = format!("{}/api/events", base.trim_end_matches('/'));
        if let Ok(mut resp) = client.get(url).send().await {
            let mut buf = String::new();
            let mut hold = crate::utf8::Utf8Hold::default();
            loop {
                let chunk = match resp.chunk().await {
                    Ok(Some(bytes)) => bytes,
                    _ => break,
                };
                buf.push_str(&hold.push(&chunk));
                while let Some(at) = buf.find("\n\n") {
                    let frame = crate::text::until(&buf, at).to_string();
                    buf.drain(..at + 2);
                    let data = frame
                        .lines()
                        .find_map(|line| line.strip_prefix("data:"))
                        .map(str::trim)
                        .unwrap_or("");
                    if data.is_empty() {
                        continue;
                    }
                    if let Ok(value) = serde_json::from_str::<serde_json::Value>(data) {
                        let kind = value["kind"].as_str().unwrap_or("hub.event");
                        st.events.emit(kind, value["payload"].clone());
                    }
                }
            }
            buf.push_str(&hold.finish());
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
}

async fn handle_persistent_chat(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(req): Json<ChatReq>,
) -> Result<ChatSse, StatusCode> {
    if st.wake_gated.load(Ordering::Relaxed) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    touch_operator(&st);
    let actor = {
        let signed = headers
            .get("x-xmesh-actor")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if !signed.trim().is_empty() {
            signed.to_string()
        } else {
            let node = headers
                .get("x-xmesh-node")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if !node.is_empty() && node != st.cfg.node.id {
                node.to_string()
            } else {
                st.cfg.node.id.clone()
            }
        }
    };
    if let Ok(mut guard) = st.usage_actors.lock() {
        guard.insert(format!("{}\n{}", req.channel, req.thread), actor);
    }
    let visibility = channel_visibility(&st, &req.channel).await;
    let public = visibility == "public" || visibility == "shared";
    let private_thread = st
        .db
        .thread_visibility(&req.channel, &req.thread)
        .await
        .unwrap_or_default()
        == "private";
    let coordinator = resolved_coordinator(&st).await;
    let coordinator_base = coordinator_http(&st, &coordinator).await;
    if should_delegate(
        coordinator == st.cfg.node.id,
        coordinator_base.as_deref(),
        public,
        private_thread,
    ) {
        return proxy_run_graph(&st, &headers, req).await;
    }
    let past = context_messages(
        st.db
            .load_thread(&req.channel, &req.thread, 100)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?,
    );
    let visibility = channel_visibility(&st, &req.channel).await;
    let public = visibility == "public" || visibility == "shared";
    let private_thread = st
        .db
        .thread_visibility(&req.channel, &req.thread)
        .await
        .unwrap_or_default()
        == "private";
    let sync_hub = public && !private_thread;

    let att_note = if req.attachments.is_empty() {
        String::new()
    } else {
        format!(
            "\n[Attached: {}]",
            req.attachments
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let who = display_name(&st).await;
    let owner = {
        let named = clean_alias(&req.owner);
        if named.is_empty() {
            who.clone()
        } else {
            named
        }
    };
    let user_detail = if owner != who {
        serde_json::json!({ "owner": owner }).to_string()
    } else {
        String::new()
    };
    let user_msg = if req.rerun {
        None
    } else {
        Some(SessionMessage {
            channel_id: req.channel.clone(),
            thread_id: req.thread.clone(),
            seq: 0,
            author: who.clone(),
            content: format!("{}{}", req.prompt, att_note),
            created_at_ms: 0,
        })
    };

    let mut turns: Vec<ChatTurn> = past
        .into_iter()
        .map(|m| ChatTurn {
            role: m.author,
            text: m.content,
            attachments: vec![],
            tool_calls: vec![],
            tool_call_id: String::new(),
        })
        .collect();
    if !req.rerun {
        turns.push(ChatTurn {
            role: who,
            text: req.prompt.clone(),
            attachments: req.attachments,
            tool_calls: vec![],
            tool_call_id: String::new(),
        });
    }

    let mut models: Vec<String> = req
        .models
        .iter()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .collect();
    if models.is_empty() {
        if let Some(one) = req
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            models.push(one.to_string());
        }
    }
    if models.is_empty() {
        let fallback = st.models.default_model().await;
        if !fallback.is_empty() {
            models.push(fallback);
        }
    }
    {
        let mut seen = HashSet::new();
        models.retain(|m| seen.insert(m.clone()));
    }
    let choices = st.models.model_choices().await;
    let ids: Vec<String> = choices.iter().map(|choice| choice.id.clone()).collect();
    let mut nodes = vec![st.cfg.node.id.clone(), "hub".to_string()];
    for choice in &choices {
        if !choice.host.is_empty() {
            nodes.push(choice.host.clone());
        }
        if let Some((host, _)) = choice.id.split_once('/') {
            if !host.is_empty() {
                nodes.push(host.to_string());
            }
        }
    }
    let tagged = crate::mentions::targets(&req.prompt, &ids, &nodes);
    let mut tagged_roles = tagged.roles.clone();
    let directed = !tagged.models.is_empty();
    if directed {
        models = tagged.models;
    }
    let _ = st
        .db
        .set_chat_models(&req.channel, &req.thread, &models, models.len() > 1)
        .await;

    let (tx, rx) = tokio::sync::mpsc::channel::<StreamEvent>(64);
    let st_bg = st.clone();
    let models_bg = models;
    for (model, role) in crate::roles::bind_prose(&req.prompt, &models_bg) {
        if !tagged_roles.iter().any(|(id, _)| id == &model) {
            tagged_roles.push((model, role));
        }
    }
    tokio::spawn(async move {
        let _clear = LiveClear {
            st: st_bg.clone(),
            channel: req.channel.clone(),
        };
        set_live(&st_bg, &req.channel, "reply", now_ms() + 600_000);
        let mut stored_user = None;
        if let Some(user_msg) = user_msg {
            let _ = tx
                .send(StreamEvent::Status {
                    text: "Saving the message...".into(),
                    model: String::new(),
                })
                .await;
            stored_user = Some(store_message(&st_bg, user_msg, sync_hub, &user_detail).await);
        }
        if !req.agentic && !directed {
            let seq = stored_user.as_ref().map(|m| m.seq).unwrap_or(0);
            let _ = tx
                .send(StreamEvent::Saved {
                    seq,
                    thread: req.thread.clone(),
                    model: String::new(),
                    last: true,
                })
                .await;
            return;
        }
        let reply_thread = if visibility == "public" && req.thread == "main" {
            if let Some(parent) = stored_user.as_ref() {
                Some(open_reply_thread(&st_bg, &req.channel, parent, sync_hub).await)
            } else {
                None
            }
        } else {
            None
        };
        let model_thread = reply_thread.clone().unwrap_or_else(|| req.thread.clone());
        if reply_thread.is_some() {
            if let Some(last) = turns.pop() {
                turns = vec![last];
            }
            let _ = st_bg
                .db
                .set_chat_models(
                    &req.channel,
                    model_thread.as_str(),
                    &models_bg,
                    models_bg.len() > 1,
                )
                .await;
        }
        let mut ready: Vec<(String, crate::flights::Ticket)> = models_bg
            .iter()
            .map(|model| {
                (
                    model.clone(),
                    open_flight(&st_bg, &req.channel, &model_thread, &req.thread, model),
                )
            })
            .collect();
        let _ = tx
            .send(StreamEvent::Status {
                text: "Building context...".into(),
                model: String::new(),
            })
            .await;
        let prompt_model = req
            .pipeline
            .as_ref()
            .filter(|_| req.roles_graph)
            .and_then(|graph| crate::roles::graph_pass(graph).into_iter().next())
            .map(|(model, _)| model)
            .or_else(|| {
                models_bg
                    .iter()
                    .find(|m| !m.starts_with("google/"))
                    .cloned()
            })
            .unwrap_or_else(|| models_bg.first().cloned().unwrap_or_default());
        let mut ctx = match tokio::time::timeout(
            std::time::Duration::from_secs(45),
            prompt_for(
                &st_bg,
                &req.channel,
                &model_thread,
                &req.prompt,
                &prompt_model,
                &req.prompt_override,
            ),
        )
        .await
        {
            Ok(Ok(text)) => text,
            _ => "Project context was not ready in time. Answer from the conversation.".into(),
        };
        let pages = prefetch_pages(&st_bg, &req.prompt).await;
        if !pages.is_empty() {
            ctx.push_str("\n\n## Web results\n");
            ctx.push_str(&pages);
        }
        let audit = if sync_hub {
            Some(serde_json::json!({
                "node_id": st_bg.cfg.node.id,
                "channel": req.channel,
                "thread": model_thread.clone()
            }))
        } else {
            None
        };
        let graph_named = req.pipeline.as_ref().is_some_and(|graph| {
            graph
                .steps
                .iter()
                .any(|step| step.models.iter().any(|model| !model.trim().is_empty()))
        });
        // A pipeline is the debate order. The catalog order, which can put a
        // CLI model first, is not used once the graph is on.
        if req.roles_graph && (req.debate || graph_named) && (models_bg.len() > 1 || graph_named) {
            for (_, ticket) in ready.drain(..) {
                st_bg.flights.end(ticket.id);
            }
            let reply_name = reply_thread.clone().unwrap_or_default();
            match freeze_graph(
                &st_bg,
                &req.channel,
                &model_thread,
                &models_bg,
                req.pipeline.clone(),
            )
            .await
            {
                Ok(graph) => {
                    let max_rounds =
                        crate::roles::graph_rounds(&graph, st_bg.cfg.models.debate_max_rounds);
                    if max_rounds == 0 {
                        graph_error(
                            &st_bg,
                            &tx,
                            &req.channel,
                            &model_thread,
                            &reply_name,
                            sync_hub,
                            "set the round count, or debate_max_rounds, before starting the role graph",
                        )
                        .await;
                        return;
                    }
                    run_role_graph(
                        &st_bg,
                        &tx,
                        &graph,
                        max_rounds,
                        &ctx,
                        &turns,
                        &audit,
                        &req.channel,
                        &model_thread,
                        &reply_name,
                        sync_hub,
                        &req.prompt,
                        &req.prompt_override,
                        req.think,
                        req.reasoning_effort.clone(),
                        req.tools,
                    )
                    .await;
                }
                Err(err) => {
                    graph_error(
                        &st_bg,
                        &tx,
                        &req.channel,
                        &model_thread,
                        &reply_name,
                        sync_hub,
                        &err,
                    )
                    .await;
                }
            }
            return;
        }
        if models_bg.is_empty() {
            for (_, ticket) in ready.drain(..) {
                st_bg.flights.end(ticket.id);
            }
            let _ = tx
                .send(StreamEvent::Delta {
                    text: "[ERROR] no model is configured".into(),
                    model: String::new(),
                })
                .await;
            let _ = tx
                .send(StreamEvent::Saved {
                    seq: 0,
                    thread: reply_thread.unwrap_or_default(),
                    model: "error".into(),
                    last: true,
                })
                .await;
            return;
        }
        if models_bg.len() > 1 {
            let _ = tx
                .send(StreamEvent::Status {
                    text: format!(
                        "Asking {} models. Each reply stands alone, and they may disagree.",
                        models_bg.len()
                    ),
                    model: String::new(),
                })
                .await;
        }
        let left = Arc::new(AtomicUsize::new(models_bg.len()));
        let max_rounds = if req.debate && models_bg.len() > 1 {
            st_bg.cfg.models.debate_max_rounds.min(6)
        } else {
            0
        };
        let has_debate = max_rounds > 0;
        let reply_name = reply_thread.unwrap_or_default();
        let assigned = crate::roles::assign(&models_bg, &tagged_roles);
        let seated = models_bg.len() > 1 || has_debate;
        let mut pending = tokio::task::JoinSet::new();
        for (model, ticket) in ready.drain(..) {
            let st_one = st_bg.clone();
            let role = assigned
                .iter()
                .find(|(id, _)| id == &model)
                .map(|(_, role)| *role)
                .unwrap_or(crate::roles::Role::Reviewer);
            let preamble =
                role_preamble(&st_one, role, &req.channel, req.debate, req.roles_graph).await;
            let ctx_one = with_role_preamble(&ctx, &preamble);
            let turns_one = turns.clone();
            let tx_one = tx.clone();
            let audit_one = audit.clone();
            let channel_one = req.channel.clone();
            let thread_one = model_thread.clone();
            let reply_one = reply_name.clone();
            let left_one = left.clone();
            let save = !has_debate;
            let think_one = req.think;
            let effort_one = req.reasoning_effort.clone();
            pending.spawn(async move {
                let ok = run_one_reply(
                    st_one,
                    model.clone(),
                    ctx_one,
                    turns_one,
                    tx_one,
                    audit_one,
                    channel_one,
                    thread_one,
                    reply_one,
                    sync_hub,
                    left_one,
                    save,
                    ticket,
                    0,
                    1,
                    role.as_str().to_string(),
                    seated,
                    think_one,
                    effort_one,
                    req.tools,
                )
                .await;
                (model, ok)
            });
        }
        let mut failed = HashSet::new();
        while let Some(joined) = pending.join_next().await {
            if let Ok((model, ok)) = joined {
                if !ok {
                    failed.insert(model);
                }
            }
        }
        let mut alive: Vec<String> = models_bg
            .iter()
            .filter(|m| !failed.contains(*m))
            .cloned()
            .collect();
        let mut rolling = crate::roles::Rolling::new(&req.prompt);
        if let Ok(history) = st_bg.db.load_thread(&req.channel, &model_thread, 100).await {
            for message in history {
                if !alive.iter().any(|id| id == &message.author) {
                    continue;
                }
                rolling.fold(
                    &message.author,
                    crate::roles::compact_reply(&message.content),
                );
            }
        }
        let mut candidate_seq = st_bg
            .db
            .load_thread(&req.channel, &model_thread, 100)
            .await
            .ok()
            .and_then(|rows| {
                rows.iter()
                    .rev()
                    .find(|m| m.author == rolling.candidate_author)
                    .map(|m| m.seq)
            })
            .unwrap_or(0);
        let mut closed = !has_debate;
        if has_debate && alive.len() >= 2 {
            for round in 1..=max_rounds {
                let freestyle = channel_is_freestyle(&st_bg, &req.channel).await;
                let speakers = if freestyle && !req.roles_graph {
                    crate::roles::freestyle_speakers(&assigned)
                } else {
                    crate::roles::speakers(&assigned, round)
                };
                if speakers.is_empty() {
                    break;
                }
                let mut still = Vec::new();
                let mut consensus_text = String::new();
                for (model, role) in &speakers {
                    if !alive.iter().any(|id| id == model) {
                        continue;
                    }
                    let _ = tx
                        .send(StreamEvent::Status {
                            text: format!(
                                "Debate round {round}/{max_rounds}: {model} as {}...",
                                role.as_str()
                            ),
                            model: model.clone(),
                        })
                        .await;
                    let seat = crate::roles::preference_line(&board_weights(&st_bg));
                    let mut brief =
                        crate::roles::render_round(&rolling, *role, model, round, max_rounds);
                    if !seat.is_empty() && matches!(role, crate::roles::Role::Architect) {
                        brief = format!("{seat}\n{brief}");
                    }
                    let mut current = model.clone();
                    let mut attempt = 1u32;
                    let mut spoke = false;
                    let seat_models: Vec<String> = assigned
                        .iter()
                        .filter(|(_, seat)| seat == role)
                        .map(|(id, _)| id.clone())
                        .collect();
                    if let Some(ready) = wait_for_seat(&st_bg, &seat_models, &current).await {
                        current = ready;
                    } else {
                        let line = crate::journal::unavailable(role.as_str());
                        rolling.note(line.clone());
                        let _ = tx
                            .send(StreamEvent::Status {
                                text: line,
                                model: current.clone(),
                            })
                            .await;
                        continue;
                    }
                    loop {
                        let budget = st_bg.cfg.ir_char_budget_for(&current);
                        let rebuilt = if attempt == 1 {
                            ctx.clone()
                        } else {
                            match tokio::time::timeout(
                                std::time::Duration::from_secs(45),
                                prompt_for(
                                    &st_bg,
                                    &req.channel,
                                    &model_thread,
                                    &req.prompt,
                                    &current,
                                    &req.prompt_override,
                                ),
                            )
                            .await
                            {
                                Ok(Ok(text)) => text,
                                _ => ctx.clone(),
                            }
                        };
                        if attempt > 1 {
                            let _ = tx
                                .send(StreamEvent::Status {
                                    text: format!(
                                        "Reassigning {} to {current} at {budget} characters (attempt {attempt}).",
                                        role.as_str()
                                    ),
                                    model: current.clone(),
                                })
                                .await;
                        }
                        let debate_turns = vec![ChatTurn {
                            role: "user".into(),
                            text: brief.clone(),
                            attachments: vec![],
                            tool_calls: vec![],
                            tool_call_id: String::new(),
                        }];
                        let ticket =
                            open_flight(&st_bg, &req.channel, &model_thread, &req.thread, &current);
                        let preamble =
                            role_preamble(&st_bg, *role, &req.channel, req.debate, req.roles_graph)
                                .await;
                        let ok = run_one_reply(
                            st_bg.clone(),
                            current.clone(),
                            with_role_preamble(&rebuilt, &preamble),
                            debate_turns,
                            tx.clone(),
                            audit.clone(),
                            req.channel.clone(),
                            model_thread.clone(),
                            reply_name.clone(),
                            sync_hub,
                            Arc::new(AtomicUsize::new(1)),
                            false,
                            ticket,
                            round,
                            attempt,
                            role.as_str().to_string(),
                            true,
                            req.think,
                            req.reasoning_effort.clone(),
                            req.tools,
                        )
                        .await;
                        if ok {
                            spoke = true;
                            break;
                        }
                        let give_up = attempt >= crate::journal::POISON_ATTEMPTS;
                        let next = if give_up {
                            None
                        } else {
                            let board = collect_board(&st_bg).await;
                            crate::orchestrate::spare(*role, &current, &assigned, &board, now_ms())
                                .map(str::to_string)
                        };
                        let Some(next) = next else {
                            let line = crate::journal::unavailable(role.as_str());
                            rolling.note(line.clone());
                            let _ = tx
                                .send(StreamEvent::Status {
                                    text: line,
                                    model: current.clone(),
                                })
                                .await;
                            persist_debate(
                                &st_bg,
                                &rolling,
                                &req.channel,
                                &model_thread,
                                round,
                                max_rounds,
                                attempt,
                                "degraded",
                            )
                            .await;
                            break;
                        };
                        current = next;
                        attempt += 1;
                    }
                    if !spoke {
                        continue;
                    }
                    still.push(current.clone());
                    let latest = st_bg
                        .db
                        .load_thread(&req.channel, &model_thread, 100)
                        .await
                        .unwrap_or_default();
                    let Some(message) = latest_reply(&latest, &current) else {
                        continue;
                    };
                    let piece = crate::roles::compact_reply(&message.content);
                    if !piece.patch.is_empty() {
                        candidate_seq = message.seq;
                    }
                    if let Some(vote) = crate::roles::auto_vote(&piece) {
                        if candidate_seq > 0 {
                            let note = match &piece.verdict {
                                crate::roles::Verdict::Reject(line) => format!("debate: {line}"),
                                crate::roles::Verdict::Consensus => "debate: consensus".into(),
                                crate::roles::Verdict::Open => String::new(),
                            };
                            let _ = st_bg
                                .db
                                .record_operator_vote(
                                    &req.channel,
                                    &model_thread,
                                    candidate_seq,
                                    vote,
                                    &note,
                                )
                                .await;
                        }
                    }
                    rolling.fold(&current, piece.clone());
                    if !piece.patch.trim().is_empty() {
                        let public = channel_is_public(&st_bg, &req.channel).await;
                        if let Some(repo) =
                            crate::sandbox::repo_for_channel(&st_bg.cfg, &req.channel, public)
                        {
                            rolling.note(crate::ir::alignment_note(&repo, &piece.patch));
                        }
                    }
                    if rolling.consensus {
                        consensus_text = message.content.chars().take(4000).collect();
                    }
                    let state = if rolling.consensus {
                        "consensus"
                    } else {
                        "open"
                    };
                    persist_debate(
                        &st_bg,
                        &rolling,
                        &req.channel,
                        &model_thread,
                        round,
                        max_rounds,
                        attempt,
                        state,
                    )
                    .await;
                }
                alive.retain(|id| {
                    still.iter().any(|kept| kept == id) || !speakers.iter().any(|(m, _)| m == id)
                });
                let done = rolling.consensus && rolling.open_issues.is_empty();
                if done {
                    let st_learn = st_bg.clone();
                    let ch_learn = req.channel.clone();
                    tokio::spawn(async move {
                        record_auto_lesson(&st_learn, &ch_learn, &consensus_text).await;
                    });
                }
                if done || alive.len() < 2 || round == max_rounds {
                    let last_seq = st_bg
                        .db
                        .load_thread(&req.channel, &model_thread, 100)
                        .await
                        .ok()
                        .and_then(|rows| rows.last().map(|m| m.seq))
                        .unwrap_or(0);
                    let _ = tx
                        .send(StreamEvent::Saved {
                            seq: last_seq,
                            thread: reply_name.clone(),
                            model: String::new(),
                            last: true,
                        })
                        .await;
                    closed = true;
                    break;
                }
            }
        }
        if has_debate {
            persist_debate(
                &st_bg,
                &rolling,
                &req.channel,
                &model_thread,
                max_rounds,
                max_rounds,
                1,
                "done",
            )
            .await;
        }
        if has_debate && !closed {
            let _ = tx
                .send(StreamEvent::Saved {
                    seq: 0,
                    thread: reply_name.clone(),
                    model: String::new(),
                    last: true,
                })
                .await;
        }
    });

    let stream = ReceiverStream::new(rx)
        .map(|ev| Ok(Event::default().data(serde_json::to_string(&ev).unwrap_or_default())));
    let stream: std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send>,
    > = Box::pin(stream);
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

#[derive(Serialize, Deserialize)]
struct NodeQuery {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    token: String,
}

#[derive(Deserialize)]
struct PrefBody {
    name: String,
    #[serde(default)]
    pinned: Option<bool>,
    #[serde(default)]
    muted: Option<bool>,
    #[serde(default)]
    archived: Option<bool>,
    #[serde(default)]
    closed: Option<bool>,
    #[serde(default)]
    mark_read: bool,
    #[serde(default)]
    bump_use: bool,
}

#[derive(Deserialize)]
struct PresenceBody {
    channel: String,
    #[serde(default)]
    viewing: bool,
}

#[derive(Serialize, Deserialize)]
struct ShareMsg {
    thread_id: String,
    seq: u64,
    author: String,
    content: String,
    created_at_ms: i64,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    edited_at_ms: i64,
}

#[derive(Serialize, Deserialize)]
struct ShareEntry {
    id: String,
    namespace: String,
    source_path: String,
    content: String,
    content_hash: String,
    entry_type: i32,
}

#[derive(Serialize, Deserialize)]
struct ShareBody {
    channel: String,
    #[serde(default)]
    origin_node: String,
    #[serde(default)]
    members: Vec<String>,
    #[serde(default)]
    messages: Vec<ShareMsg>,
    #[serde(default)]
    entries: Vec<ShareEntry>,
    #[serde(default)]
    token_hash: String,
}

#[derive(Serialize, Deserialize)]
struct AuditBody {
    #[serde(default)]
    node_id: String,
    action: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    detail: String,
}

fn authorize(st: &WebState, headers: &HeaderMap, body: &[u8]) -> Result<String, StatusCode> {
    let node = headers
        .get("x-xmesh-node")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let ts = headers
        .get("x-xmesh-ts")
        .and_then(|value| value.to_str().ok())
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let sig = headers
        .get("x-xmesh-sig")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    crate::identity::resolve_peer(&st.peer_keys, &node, ts, sig, body)
        .map_err(|_| StatusCode::FORBIDDEN)
}

async fn signed_post(
    st: &WebState,
    url: &str,
    kind: &str,
    parts: &[&str],
    payload: &impl Serialize,
) -> Result<reqwest::Response, StatusCode> {
    let body = serde_json::to_vec(payload).map_err(|_| StatusCode::BAD_REQUEST)?;
    let canon = crate::identity::canonical(kind, parts);
    let ts = now_ms();
    let client = hub_client(&st.cfg, 60);
    let mut req = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-xmesh-node", &st.cfg.node.id)
        .body(body);
    if let Some(key) = &st.node_key {
        let sig = crate::identity::sign(key, &st.cfg.node.id, ts, &canon);
        req = req
            .header("x-xmesh-ts", ts.to_string())
            .header("x-xmesh-sig", sig);
    }
    req.send().await.map_err(|_| StatusCode::BAD_GATEWAY)
}

async fn publish_audit(st: &WebState, action: &str, channel: &str, thread: &str, detail: &str) {
    if let Some(base) = master_http(&st.cfg) {
        let payload = AuditBody {
            node_id: st.cfg.node.id.clone(),
            action: action.to_string(),
            channel: channel.to_string(),
            thread: thread.to_string(),
            detail: detail.to_string(),
        };
        let _ = signed_post(
            st,
            &format!("{}/api/audit", base.trim_end_matches('/')),
            "audit",
            &[action, channel, thread, detail],
            &payload,
        )
        .await;
        return;
    }
    let _ = st
        .db
        .record_audit(&st.cfg.node.id, action, channel, thread, detail)
        .await;
}

async fn handle_channel_state(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PrefBody>,
) -> Result<StatusCode, StatusCode> {
    if storage_name(&body.name).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let mut pref = st
        .db
        .get_pref(&body.name)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Some(v) = body.pinned {
        pref.pinned = v;
    }
    if let Some(v) = body.muted {
        pref.muted = v;
    }
    if body.name != "general" {
        if let Some(v) = body.archived {
            pref.archived = v;
        }
        if let Some(v) = body.closed {
            pref.closed = v;
        }
    }
    if body.bump_use {
        pref.use_count = pref.use_count.saturating_add(1);
    }
    if body.mark_read {
        let seq = high_water(&st, &body.name).await;
        pref.last_read_seq = pref.last_read_seq.max(seq);
    }
    st.db
        .save_pref(&pref)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(StatusCode::OK)
}

fn storage_name(name: &str) -> Result<(), ()> {
    crate::storage::validate_channel_name(name).map_err(|_| ())
}

async fn handle_presence(
    State(st): State<Arc<WebState>>,
    Json(body): Json<PresenceBody>,
) -> StatusCode {
    if let Ok(mut presence) = st.presence.lock() {
        presence.channel = body.channel;
        presence.viewing = body.viewing;
    }
    touch_operator(&st);
    StatusCode::OK
}

async fn handle_audit(
    State(st): State<Arc<WebState>>,
) -> Result<Json<Vec<AuditEvent>>, StatusCode> {
    if let Some(base) = master_http(&st.cfg) {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(8))
            .build()
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let rows = client
            .get(format!("{}/api/audit", base.trim_end_matches('/')))
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?
            .json()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        return Ok(Json(rows));
    }
    st.db
        .list_audit(80)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn handle_audit_post(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(body): Json<AuditBody>,
) -> Result<StatusCode, StatusCode> {
    if master_http(&st.cfg).is_some() {
        return Err(StatusCode::FORBIDDEN);
    }
    let canon = crate::identity::canonical(
        "audit",
        &[&body.action, &body.channel, &body.thread, &body.detail],
    );
    let verified = authorize(&st, &headers, &canon)?;
    let node = if st.peer_keys.is_empty() {
        if body.node_id.is_empty() {
            st.cfg.node.id.clone()
        } else {
            body.node_id
        }
    } else {
        verified
    };
    st.db
        .record_audit(
            &node,
            &body.action,
            &body.channel,
            &body.thread,
            &body.detail,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::OK)
}

async fn handle_mesh_channels(
    State(st): State<Arc<WebState>>,
    Query(q): Query<NodeQuery>,
) -> Result<Json<Vec<ChannelRow>>, StatusCode> {
    st.db
        .channels_visible_to(&q.node_id)
        .await
        .map(Json)
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn handle_mesh_activity(
    State(st): State<Arc<WebState>>,
    Query(q): Query<NodeQuery>,
) -> Result<Json<std::collections::HashMap<String, i64>>, StatusCode> {
    let visible = st
        .db
        .channels_visible_to(&q.node_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let allowed: std::collections::HashSet<_> = visible.into_iter().map(|c| c.name).collect();
    let rows = st
        .db
        .activity()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        rows.into_iter()
            .filter(|(name, _)| allowed.contains(name))
            .collect(),
    ))
}

async fn handle_mesh_history(
    State(st): State<Arc<WebState>>,
    Query(q): Query<NodeQuery>,
) -> Result<Json<Vec<ShareMsg>>, StatusCode> {
    let Some(ch) = st
        .db
        .get_channel(&q.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    if ch.visibility == "private" {
        return Err(StatusCode::FORBIDDEN);
    }
    if ch.visibility == "shared" {
        let member = st
            .db
            .member_state(&q.channel, &q.node_id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if member.is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let thread = if q.thread.is_empty() {
        "main"
    } else {
        &q.thread
    };
    let msgs = st
        .db
        .load_sync(&q.channel, thread, 400)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        msgs.into_iter()
            .map(|m| ShareMsg {
                thread_id: m.message.thread_id,
                seq: m.message.seq,
                author: m.message.author,
                content: m.message.content,
                created_at_ms: m.message.created_at_ms,
                deleted: m.deleted,
                edited_at_ms: m.edited_at_ms,
            })
            .collect(),
    ))
}

async fn fetch_shared_history(
    cfg: &AppConfig,
    base: &str,
    node_id: &str,
    channel: &str,
    thread: &str,
) -> Option<Vec<ShareMsg>> {
    let client = hub_client(cfg, 8);
    let msgs: Vec<ShareMsg> = client
        .get(format!("{}/api/mesh/history", base.trim_end_matches('/')))
        .query(&[
            ("node_id", node_id),
            ("channel", channel),
            ("thread", thread),
        ])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    Some(msgs)
}

async fn apply_share(st: &WebState, body: ShareBody) -> Result<(), StatusCode> {
    if storage_name(&body.channel).is_err() || body.channel == "general" {
        return Err(StatusCode::BAD_REQUEST);
    }
    st.db
        .upsert_channel(&ChannelRow {
            name: body.channel.clone(),
            visibility: "shared".into(),
            namespace: body.channel.clone(),
            origin_node: body.origin_node.clone(),
            context_namespaces: vec![body.channel.clone()],
            updated_at_ms: 0,
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut members = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for node in std::iter::once(body.origin_node.clone()).chain(body.members) {
        if node.is_empty() || !seen.insert(node.clone()) {
            continue;
        }
        let role = if node == body.origin_node {
            "owner"
        } else {
            "member"
        };
        members.push((node, role.to_string(), "active".to_string()));
    }
    st.db
        .set_members(&body.channel, &members)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    for msg in body.messages.into_iter().take(400) {
        let _ = st
            .db
            .append_message(&SessionMessage {
                channel_id: body.channel.clone(),
                thread_id: msg.thread_id,
                seq: msg.seq,
                author: msg.author,
                content: msg.content,
                created_at_ms: msg.created_at_ms,
            })
            .await;
    }
    for entry in body.entries.into_iter().take(200) {
        let _ = st
            .db
            .upsert_proto(
                &ContextEntry {
                    id: entry.id,
                    namespace: entry.namespace,
                    entry_type: entry.entry_type,
                    source_path: entry.source_path,
                    content: entry.content,
                    content_hash: entry.content_hash,
                    embedding: vec![],
                    updated_at_ms: now_ms(),
                    origin_node: body.origin_node.clone(),
                    meta: Default::default(),
                },
                false,
            )
            .await;
    }
    let _ = st
        .db
        .record_audit(
            &body.origin_node,
            "channel.share",
            &body.channel,
            "main",
            &members
                .iter()
                .map(|(n, _, _)| n.as_str())
                .collect::<Vec<_>>()
                .join(","),
        )
        .await;
    if !body.token_hash.is_empty() {
        let _ = st.db.put_invite(&body.channel, &body.token_hash).await;
    }
    Ok(())
}

async fn handle_mesh_share(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(mut body): Json<ShareBody>,
) -> Result<StatusCode, StatusCode> {
    let listed = body.members.join(",");
    let canon = crate::identity::canonical(
        "share",
        &[&body.channel, &body.origin_node, &listed, &body.token_hash],
    );
    if !st.peer_keys.is_empty() {
        body.origin_node = authorize(&st, &headers, &canon)?;
    }
    apply_share(&st, body).await?;
    Ok(StatusCode::OK)
}

async fn apply_join(
    st: &WebState,
    node_id: &str,
    channel: &str,
    token: &str,
) -> Result<(), StatusCode> {
    let member = st
        .db
        .member_state(channel, node_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if member.is_none() {
        let hash = blake3::hash(token.as_bytes()).to_hex().to_string();
        let invited =
            !token.is_empty() && st.db.invite_matches(channel, &hash).await.unwrap_or(false);
        if !invited {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    let ch = st
        .db
        .get_channel(channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let mut names = st
        .db
        .list_members(channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !names.iter().any(|name| name == node_id) {
        names.push(node_id.to_string());
    }
    let members = names
        .into_iter()
        .map(|name| {
            let role = if name == ch.origin_node {
                "owner"
            } else {
                "member"
            };
            (name, role.to_string(), "active".to_string())
        })
        .collect::<Vec<_>>();
    st.db
        .set_members(channel, &members)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let _ = st
        .db
        .record_audit(node_id, "channel.join", channel, "main", "")
        .await;
    Ok(())
}

async fn handle_mesh_join(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(body): Json<NodeQuery>,
) -> Result<StatusCode, StatusCode> {
    let canon = crate::identity::canonical("join", &[&body.channel, &body.node_id, &body.token]);
    let node = if st.peer_keys.is_empty() {
        body.node_id.clone()
    } else {
        authorize(&st, &headers, &canon)?
    };
    apply_join(&st, &node, &body.channel, &body.token).await?;
    Ok(StatusCode::OK)
}

async fn handle_join(
    State(st): State<Arc<WebState>>,
    Json(body): Json<NodeQuery>,
) -> Result<StatusCode, StatusCode> {
    if let Some(base) = mesh_base(&st.cfg) {
        let payload = NodeQuery {
            node_id: st.cfg.node.id.clone(),
            channel: body.channel.clone(),
            thread: String::new(),
            token: body.token.clone(),
        };
        let resp = signed_post(
            &st,
            &format!("{}/api/mesh/join", base.trim_end_matches('/')),
            "join",
            &[&payload.channel, &payload.node_id, &payload.token],
            &payload,
        )
        .await?;
        return if resp.status().is_success() {
            Ok(StatusCode::OK)
        } else if resp.status() == StatusCode::FORBIDDEN {
            Err(StatusCode::FORBIDDEN)
        } else {
            Err(StatusCode::BAD_GATEWAY)
        };
    }
    apply_join(&st, &st.cfg.node.id, &body.channel, &body.token).await?;
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct InspectBody {
    #[serde(default)]
    diff: String,
}

async fn handle_inspect(
    State(st): State<Arc<WebState>>,
    Json(body): Json<InspectBody>,
) -> Json<serde_json::Value> {
    let mut findings = crate::executor::inspect_diff(&body.diff);
    append_command_findings(
        &mut findings,
        &st.cfg.git.inspect_command,
        &body.diff,
        "inspector",
    )
    .await;
    append_command_findings(
        &mut findings,
        &st.cfg.git.status_command,
        &body.diff,
        "status",
    )
    .await;
    Json(serde_json::json!({ "findings": findings, "blocks_approve": false }))
}

async fn append_command_findings(
    findings: &mut Vec<String>,
    argv: &[String],
    diff: &str,
    label: &str,
) {
    let Some(bin) = argv.first() else {
        return;
    };
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(argv.iter().skip(1));
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    match cmd.spawn() {
        Ok(mut child) => {
            if let Some(mut stdin) = child.stdin.take() {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(diff.as_bytes()).await;
            }
            match tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
                .await
            {
                Ok(Ok(out)) => {
                    for line in String::from_utf8_lossy(&out.stdout).lines().take(20) {
                        if !line.trim().is_empty() {
                            findings.push(line.trim().to_string());
                        }
                    }
                    if !out.status.success() {
                        findings.push(format!("{label} reported a problem"));
                    }
                }
                _ => findings.push(format!("{label} timed out")),
            }
        }
        Err(_) => findings.push(format!("{label} could not start")),
    }
}

#[derive(Deserialize)]
struct AgenticBody {
    channel: String,
    enabled: bool,
}

async fn handle_agentic_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ThreadsQuery>,
) -> Json<serde_json::Value> {
    let key = agentic_key(&q.channel);
    let enabled = st.db.get_setting(&key).await.unwrap_or_default() != "0";
    Json(serde_json::json!({ "enabled": enabled }))
}

async fn handle_agentic_set(
    State(st): State<Arc<WebState>>,
    Json(body): Json<AgenticBody>,
) -> StatusCode {
    let key = agentic_key(&body.channel);
    let value = if body.enabled { "1" } else { "0" };
    if st.db.set_setting(&key, value).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::OK
}

async fn handle_auto_apply_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ThreadsQuery>,
) -> Json<serde_json::Value> {
    let enabled = auto_apply_enabled(&st, &q.channel).await;
    Json(serde_json::json!({ "enabled": enabled }))
}

async fn handle_auto_apply_set(
    State(st): State<Arc<WebState>>,
    Json(body): Json<AgenticBody>,
) -> StatusCode {
    let key = auto_apply_key(&body.channel);
    let value = if body.enabled { "1" } else { "0" };
    if st.db.set_setting(&key, value).await.is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::OK
}

#[derive(Deserialize)]
struct SuggestBody {
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    prefix: String,
}

async fn handle_suggest_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<ThreadsQuery>,
) -> Json<serde_json::Value> {
    let enabled = st
        .db
        .get_setting(&suggest_key(&q.channel))
        .await
        .unwrap_or_default()
        != "0";
    Json(serde_json::json!({ "enabled": enabled }))
}

async fn handle_suggest_set(
    State(st): State<Arc<WebState>>,
    Json(body): Json<AgenticBody>,
) -> StatusCode {
    let value = if body.enabled { "1" } else { "0" };
    if st
        .db
        .set_setting(&suggest_key(&body.channel), value)
        .await
        .is_err()
    {
        return StatusCode::INTERNAL_SERVER_ERROR;
    }
    StatusCode::OK
}

async fn handle_suggest(
    State(st): State<Arc<WebState>>,
    Json(body): Json<SuggestBody>,
) -> Json<serde_json::Value> {
    let empty = serde_json::json!({ "completion": "", "source": "none" });
    if body.prefix.trim().is_empty() {
        return Json(empty);
    }
    if st
        .db
        .get_setting(&suggest_key(&body.channel))
        .await
        .unwrap_or_default()
        == "0"
    {
        return Json(empty);
    }
    let choices = st.models.model_choices().await;
    let models: Vec<String> = choices.into_iter().map(|choice| choice.id).collect();
    let namespaces = match st.db.get_channel(&body.channel).await {
        Ok(Some(ch)) => ch.context_namespaces,
        _ => vec![body.channel.clone()],
    };
    let mut paths = Vec::new();
    let mut symbols = Vec::new();
    let mut prompts = Vec::new();
    for ns in &namespaces {
        let Ok(entries) = st.db.load_entries(Some(ns)).await else {
            continue;
        };
        for entry in entries.into_iter().take(200) {
            if !entry.source_path.is_empty() {
                paths.push(entry.source_path);
            }
            if entry.entry_type == ENTRY_EXEMPLAR {
                if let Some(task) = entry.content.lines().find(|line| line.starts_with("Task:")) {
                    prompts.push(task.trim_start_matches("Task:").trim().to_string());
                }
            }
            if symbols.len() < 8_000 {
                for line in entry.content.lines().take(40) {
                    symbols.extend(crate::suggest::identifier_tokens(line));
                    if symbols.len() >= 8_000 {
                        break;
                    }
                }
            }
        }
    }
    let thread = if body.thread.trim().is_empty() {
        "main"
    } else {
        body.thread.trim()
    };
    if let Ok(rows) = st.db.load_thread(&body.channel, thread, 50).await {
        for message in rows.into_iter().rev() {
            if crate::models::is_human_role(&message.author) && !message.content.trim().is_empty() {
                prompts.push(message.content);
            }
        }
    }
    if let Ok(rows) = st.db.recent_channel_messages(&body.channel, 50).await {
        for message in rows {
            if crate::models::is_human_role(&message.author) && !message.content.trim().is_empty() {
                prompts.push(message.content);
            }
        }
    }
    if let Some(suffix) =
        crate::suggest::index_suffix(&body.prefix, &models, &paths, &symbols, &prompts)
    {
        return Json(serde_json::json!({ "completion": suffix, "source": "index" }));
    }
    let model = st.cfg.models.autocomplete_model.clone();
    let inflight = st.local_inflight.load(Ordering::Relaxed);
    if !crate::suggest::allow_llm(&body.prefix, &model, inflight) {
        return Json(empty);
    }
    let files = paths.into_iter().take(8).collect::<Vec<_>>().join(", ");
    let system = format!(
        "Complete the user's partial coding prompt in 1 short phrase (max 15 words).\n\
         Output ONLY the continuation text that immediately follows the prefix. No quotes, no markdown, no explanation.\n\
         Project files: {files}"
    );
    let turns = [ChatTurn {
        role: "user".into(),
        text: format!("Partial input: {}", body.prefix),
        attachments: vec![],
        tool_calls: vec![],
        tool_call_id: String::new(),
    }];
    let budget = std::time::Duration::from_millis(st.cfg.models.autocomplete_timeout_ms.max(100));
    let generated = tokio::time::timeout(budget, st.models.generate(&model, &system, &turns)).await;
    match generated {
        Ok(Ok(text)) => {
            let suffix = crate::suggest::llm_suffix(&body.prefix, &text);
            if suffix.is_empty() {
                Json(empty)
            } else {
                Json(serde_json::json!({ "completion": suffix, "source": "llm" }))
            }
        }
        _ => Json(empty),
    }
}

#[derive(Deserialize)]
struct ChatSearchReq {
    query: String,
    #[serde(default)]
    private: bool,
    #[serde(default)]
    page: usize,
    #[serde(default)]
    all: bool,
}

async fn handle_chat_search_cancel(State(st): State<Arc<WebState>>) -> StatusCode {
    st.search_cancel.store(true, Ordering::Relaxed);
    st.search_gen.fetch_add(1, Ordering::Relaxed);
    StatusCode::OK
}

async fn handle_internal_chat_search(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<crate::chat_search::SearchPage>, StatusCode> {
    authorize(&st, &headers, &body)?;
    let mut req: ChatSearchReq =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    req.all = true;
    req.private = false;
    let page = run_chat_search(&st, &req, false, None).await?;
    Ok(Json(page))
}

async fn handle_chat_search(
    State(st): State<Arc<WebState>>,
    Json(req): Json<ChatSearchReq>,
) -> Result<ChatSse, StatusCode> {
    st.search_cancel.store(true, Ordering::Relaxed);
    let gen = st.search_gen.fetch_add(1, Ordering::Relaxed) + 1;
    st.search_cancel.store(false, Ordering::Relaxed);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, Infallible>>(16);
    let st_bg = st.clone();
    tokio::spawn(async move {
        let send = |value: serde_json::Value| {
            let tx = tx.clone();
            async move {
                let _ = tx.send(Ok(Event::default().data(value.to_string()))).await;
            }
        };
        send(serde_json::json!({"type":"progress","scanned":0})).await;
        match run_chat_search(&st_bg, &req, true, Some((gen, tx.clone()))).await {
            Ok(page) => {
                if st_bg.search_gen.load(Ordering::Relaxed) != gen
                    || st_bg.search_cancel.load(Ordering::Relaxed)
                {
                    send(serde_json::json!({"type":"cancelled"})).await;
                } else {
                    send(serde_json::json!({"type":"done","page": page})).await;
                }
            }
            Err(status) => {
                send(serde_json::json!({"type":"error","status": status.as_u16()})).await;
            }
        }
    });
    let stream: std::pin::Pin<
        Box<dyn tokio_stream::Stream<Item = Result<Event, Infallible>> + Send>,
    > = Box::pin(ReceiverStream::new(rx));
    Ok(Sse::new(stream).keep_alive(KeepAlive::default()))
}

async fn run_chat_search(
    st: &WebState,
    req: &ChatSearchReq,
    merge_hub: bool,
    progress: Option<(u64, tokio::sync::mpsc::Sender<Result<Event, Infallible>>)>,
) -> Result<crate::chat_search::SearchPage, StatusCode> {
    let query =
        crate::chat_search::compile_query(&req.query).map_err(|_| StatusCode::BAD_REQUEST)?;
    let mut channels = st
        .db
        .list_channel_rows()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    channels.sort_by_key(|row| {
        crate::chat_search::channel_rank(&row.visibility, req.private).unwrap_or(9)
    });
    let query_emb = if st.models.embeddings_configured().await {
        st.models.embed_text(&query.raw).await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    for channel in channels {
        if crate::chat_search::channel_rank(&channel.visibility, req.private).is_none() {
            continue;
        }
        if search_stopped(st, progress.as_ref().map(|item| item.0)) {
            break;
        }
        let threads = st.db.list_threads(&channel.name).await.unwrap_or_default();
        for thread in threads {
            if search_stopped(st, progress.as_ref().map(|item| item.0)) {
                break;
            }
            let rows = st
                .db
                .load_shown(&channel.name, &thread, 500)
                .await
                .unwrap_or_default();
            for row in rows {
                scanned += 1;
                if scanned.is_multiple_of(20) {
                    if let Some((_, tx)) = progress.as_ref() {
                        let _ = tx
                            .send(Ok(Event::default().data(
                                serde_json::json!({"type":"progress","scanned": scanned})
                                    .to_string(),
                            )))
                            .await;
                    }
                    tokio::task::yield_now().await;
                }
                let mut embedding = Vec::new();
                let body_hits =
                    crate::chat_search::count_matches(&query.regex, &row.message.content);
                let thought_hits = crate::chat_search::count_matches(&query.regex, &row.thought);
                if !query_emb.is_empty() && body_hits == 0 && thought_hits == 0 {
                    let text = if row.message.content.trim().is_empty() {
                        row.thought.as_str()
                    } else {
                        row.message.content.as_str()
                    };
                    embedding = st.models.embed_text(text).await.unwrap_or_default();
                }
                let doc = crate::chat_search::SearchDoc {
                    channel: channel.name.clone(),
                    thread: thread.clone(),
                    seq: row.message.seq,
                    author: row.message.author.clone(),
                    body: row.message.content.clone(),
                    thought: row.thought.clone(),
                    created_at_ms: row.message.created_at_ms,
                    visibility: channel.visibility.clone(),
                    embedding,
                };
                if let Some(hit) = crate::chat_search::score_doc(&doc, &query, &query_emb) {
                    hits.push(hit);
                }
            }
        }
    }
    if merge_hub {
        if let Some(base) = master_url(&st.cfg) {
            if let Ok(remote) = fetch_hub_search(st, base, req).await {
                for group in remote.groups {
                    for hit in group.hits {
                        if !hits.iter().any(|seen| {
                            seen.channel == hit.channel
                                && seen.thread == hit.thread
                                && seen.seq == hit.seq
                        }) {
                            hits.push(hit);
                        }
                    }
                }
            }
        }
    }
    crate::chat_search::sort_hits(&mut hits);
    if req.all {
        Ok(crate::chat_search::page_hits_sized(
            hits,
            0,
            usize::MAX / 4,
            &query,
        ))
    } else {
        Ok(crate::chat_search::page_hits(hits, req.page, &query))
    }
}

fn search_stopped(st: &WebState, gen: Option<u64>) -> bool {
    st.search_cancel.load(Ordering::Relaxed)
        || gen
            .map(|want| st.search_gen.load(Ordering::Relaxed) != want)
            .unwrap_or(false)
}

async fn fetch_hub_search(
    st: &WebState,
    base: &str,
    req: &ChatSearchReq,
) -> Result<crate::chat_search::SearchPage, StatusCode> {
    let payload = serde_json::json!({
        "query": req.query,
        "private": false,
        "page": 0,
        "all": true
    });
    let body = serde_json::to_vec(&payload).map_err(|_| StatusCode::BAD_REQUEST)?;
    let ts = now_ms();
    let client = hub_client(&st.cfg, 60);
    let url = format!("{}/api/internal/chat-search", base.trim_end_matches('/'));
    let mut builder = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-xmesh-node", &st.cfg.node.id)
        .body(body.clone());
    if let Some(key) = &st.node_key {
        let sig = crate::identity::sign(key, &st.cfg.node.id, ts, &body);
        builder = builder
            .header("x-xmesh-ts", ts.to_string())
            .header("x-xmesh-sig", sig);
    }
    let resp = builder.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !resp.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    resp.json().await.map_err(|_| StatusCode::BAD_GATEWAY)
}

async fn handle_mcp(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Json(req): Json<serde_json::Value>,
) -> axum::response::Response {
    touch_operator(&st);
    if st.wake_gated.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if headers.get("x-xmesh-hop").is_none() {
        if let Some(node) = mcp_target(&req) {
            if node != st.cfg.node.id && node != "local" {
                if let Some(base) = mcp_node_http(&st, &node) {
                    return forward_mcp(&base, &req).await;
                }
            }
        }
    }
    match crate::mcp::handle_request(st.db.as_ref(), &st.cfg.node.id, &req).await {
        Some(mut resp) => {
            attach_code_rag(&st, &req, &mut resp).await;
            Json(resp).into_response()
        }
        None => StatusCode::NO_CONTENT.into_response(),
    }
}

async fn attach_code_rag(st: &WebState, req: &serde_json::Value, resp: &mut serde_json::Value) {
    let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    if method == "tools/list" {
        if let Some(tools) = resp
            .pointer_mut("/result/tools")
            .and_then(|v| v.as_array_mut())
        {
            tools.push(serde_json::json!({
                "name": "xmesh_search_code",
                "description": "Search the code RAG index. project_name defaults to the channel.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "project_name": { "type": "string" },
                        "channel": { "type": "string" }
                    },
                    "required": ["query"]
                }
            }));
            tools.push(serde_json::json!({
                "name": "xmesh_index_code",
                "description": "Index a repository path into the code RAG server.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "repo_path": { "type": "string" },
                        "project_name": { "type": "string" }
                    },
                    "required": ["repo_path"]
                }
            }));
        }
        return;
    }
    if method != "tools/call" {
        return;
    }
    let name = req
        .pointer("/params/name")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if name != "xmesh_search_code" && name != "xmesh_index_code" {
        return;
    }
    let url = st.cfg.mcp.code_rag_url.trim();
    let args = req
        .pointer("/params/arguments")
        .cloned()
        .unwrap_or(serde_json::json!({}));
    let text = if url.is_empty() {
        "mcp.code_rag_url is empty".to_string()
    } else if name == "xmesh_index_code" {
        let repo = args.get("repo_path").and_then(|v| v.as_str()).unwrap_or("");
        let project = args
            .get("project_name")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        crate::code_rag::index(url, repo, project)
            .await
            .unwrap_or_else(|err| err)
    } else {
        let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
        let project = args
            .get("project_name")
            .or_else(|| args.get("channel"))
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        crate::code_rag::search(url, query, project)
            .await
            .unwrap_or_else(|err| err)
    };
    if let Some(obj) = resp.as_object_mut() {
        obj.remove("error");
        obj.insert(
            "result".into(),
            serde_json::json!({
                "content": [{ "type": "text", "text": text }],
                "isError": false
            }),
        );
    }
}

fn mcp_target(req: &serde_json::Value) -> Option<String> {
    let node = req
        .pointer("/params/arguments/node")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    if node.is_empty() {
        None
    } else {
        Some(node.to_string())
    }
}

fn mcp_node_http(st: &WebState, node: &str) -> Option<String> {
    if node == "hub" {
        return master_http(&st.cfg).map(str::to_string);
    }
    st.neighbors
        .lock()
        .ok()?
        .iter()
        .find(|item| item.name == node)
        .map(|item| item.base.clone())
}

async fn forward_mcp(base: &str, req: &serde_json::Value) -> axum::response::Response {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": req.get("id").cloned().unwrap_or(serde_json::Value::Null),
                "error": { "code": -32000, "message": err.to_string() }
            }))
            .into_response();
        }
    };
    let url = format!("{}/api/mcp", base.trim_end_matches('/'));
    match client
        .post(url)
        .header("x-xmesh-hop", "1")
        .json(req)
        .send()
        .await
    {
        Ok(resp) if resp.status() == reqwest::StatusCode::NO_CONTENT => {
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(resp) => {
            let status =
                StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
            let text = resp.text().await.unwrap_or_default();
            (status, text).into_response()
        }
        Err(err) => Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": req.get("id").cloned().unwrap_or(serde_json::Value::Null),
            "error": { "code": -32000, "message": format!("node unreachable: {err}") }
        }))
        .into_response(),
    }
}

fn analytics_node(author: &str) -> String {
    author
        .split_once('/')
        .map(|(node, _)| node.to_string())
        .unwrap_or_else(|| author.to_string())
}

fn utc_day(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let y = y + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

async fn handle_analytics(State(st): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let rows = st.db.message_activity().await.unwrap_or_default();
    let mut messages = 0i64;
    let mut input = 0i64;
    let mut output = 0i64;
    let mut users: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();
    let mut models: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();
    let mut nodes: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();
    let mut channels: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();
    let mut days: std::collections::BTreeMap<String, (i64, i64)> =
        std::collections::BTreeMap::new();
    for (author, channel, created, bytes) in rows {
        messages += 1;
        let tokens = (bytes.max(0) / 4).max(if bytes > 0 { 1 } else { 0 });
        let node = analytics_node(&author);
        let node_row = nodes.entry(node).or_insert((0, 0));
        node_row.0 += 1;
        node_row.1 += tokens;
        let channel_row = channels.entry(channel).or_insert((0, 0));
        channel_row.0 += 1;
        channel_row.1 += tokens;
        let day_row = days.entry(utc_day(created)).or_insert((0, 0));
        day_row.0 += 1;
        day_row.1 += tokens;
        if crate::models::is_human_role(&author) {
            input += tokens;
            let row = users.entry(author).or_insert((0, 0));
            row.0 += 1;
            row.1 += tokens;
        } else if author != "error" {
            output += tokens;
            let row = models.entry(author).or_insert((0, 0));
            row.0 += 1;
            row.1 += tokens;
        }
    }
    let mut up = 0i64;
    let mut down = 0i64;
    if let Ok(details) = st.db.vote_details().await {
        for detail in details {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&detail) else {
                continue;
            };
            match value
                .pointer("/feedback/operator_vote")
                .and_then(|v| v.as_i64())
            {
                Some(1) => up += 1,
                Some(-1) => down += 1,
                _ => {}
            }
        }
    }
    let pack = |map: std::collections::BTreeMap<String, (i64, i64)>| {
        map.into_iter()
            .map(|(name, (count, tokens))| {
                serde_json::json!({ "name": name, "messages": count, "tokens": tokens })
            })
            .collect::<Vec<_>>()
    };
    Json(serde_json::json!({
        "messages": messages,
        "tokens": { "input": input, "output": output, "total": input + output, "estimated": true },
        "users": pack(users),
        "models": pack(models),
        "nodes": pack(nodes),
        "channels": pack(channels),
        "days": days.into_iter().map(|(day, (count, tokens))| {
            serde_json::json!({ "day": day, "messages": count, "tokens": tokens })
        }).collect::<Vec<_>>(),
        "votes": { "up": up, "down": down }
    }))
}

#[derive(Deserialize)]
struct BranchBody {
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    branch: String,
}

async fn handle_branch_get(
    State(st): State<Arc<WebState>>,
    Query(q): Query<BranchBody>,
) -> Json<serde_json::Value> {
    let thread = if q.thread.trim().is_empty() {
        "main"
    } else {
        q.thread.trim()
    };
    let key = setting_key("br", &format!("{}\n{thread}", q.channel));
    let branch = st.db.get_setting(&key).await.unwrap_or_default();
    Json(serde_json::json!({ "branch": branch }))
}

async fn handle_branch_set(
    State(st): State<Arc<WebState>>,
    Json(body): Json<BranchBody>,
) -> Json<serde_json::Value> {
    let thread = if body.thread.trim().is_empty() {
        "main"
    } else {
        body.thread.trim()
    };
    if body.branch.trim().is_empty() {
        let key = setting_key("br", &format!("{}\n{thread}", body.channel));
        let branch = st.db.get_setting(&key).await.unwrap_or_default();
        return Json(serde_json::json!({ "branch": branch, "text": "" }));
    }
    let text = bind_branch(&st, &body.channel, thread, &body.branch).await;
    Json(serde_json::json!({ "branch": body.branch.trim(), "text": text }))
}

#[derive(Deserialize)]
struct GitBody {
    #[serde(default)]
    op: String,
    #[serde(default)]
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    from: String,
    #[serde(default)]
    onto: String,
    #[serde(default)]
    left: String,
    #[serde(default)]
    right: String,
    #[serde(default)]
    diff: String,
    #[serde(default)]
    note: String,
}

async fn handle_git(
    State(st): State<Arc<WebState>>,
    Json(body): Json<GitBody>,
) -> Json<serde_json::Value> {
    let thread = if body.thread.trim().is_empty() {
        "main"
    } else {
        body.thread.trim()
    };
    let public = channel_is_public(&st, &body.channel).await;
    if body.op == "note" {
        return Json(store_deploy_note(&st, &body.channel, thread, &body.note, public).await);
    }
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, &body.channel, public) else {
        if public {
            if let Some(url) = master_http(&st.cfg) {
                let payload = serde_json::json!({
                    "op": body.op,
                    "channel": body.channel,
                    "thread": thread,
                    "name": body.name,
                    "from": body.from,
                    "onto": body.onto,
                    "left": body.left,
                    "right": body.right,
                    "diff": body.diff,
                    "note": body.note
                });
                if let Ok(resp) = hub_client(&st.cfg, 60)
                    .post(format!("{}/api/git", url.trim_end_matches('/')))
                    .json(&payload)
                    .send()
                    .await
                {
                    if let Ok(value) = resp.json::<serde_json::Value>().await {
                        return Json(value);
                    }
                }
            }
        }
        return Json(serde_json::json!({
            "ok": false,
            "text": "no local repository is configured for this channel"
        }));
    };
    let key = setting_key("br", &format!("{}\n{thread}", body.channel));
    let current = st.db.get_setting(&key).await.unwrap_or_default();
    match body.op.as_str() {
        "branches" => match crate::sandbox::list_branches(&repo) {
            Ok(branches) => Json(serde_json::json!({
                "ok": true,
                "branch": current,
                "branches": branches
            })),
            Err(err) => Json(serde_json::json!({ "ok": false, "text": err })),
        },
        "fork" => {
            let name = body.name.trim();
            let from = if body.from.trim().is_empty() {
                if current.trim().is_empty() {
                    "HEAD"
                } else {
                    current.trim()
                }
            } else {
                body.from.trim()
            };
            if from == "HEAD" {
                return Json(serde_json::json!({
                    "ok": false,
                    "text": "pick a base branch first"
                }));
            }
            if let Err(err) = crate::sandbox::create_branch(&repo, name, from) {
                return Json(serde_json::json!({ "ok": false, "text": err }));
            }
            let root = match crate::sandbox::root(&st.cfg) {
                Ok(path) => path,
                Err(err) => return Json(serde_json::json!({ "ok": false, "text": err })),
            };
            let dest = crate::sandbox::worktree_dir(&root, &body.channel, thread);
            if let Err(err) = crate::sandbox::ensure_attached(&repo, name, &dest) {
                return Json(serde_json::json!({ "ok": false, "text": err }));
            }
            let _ = st.db.set_setting(&key, name).await;
            Json(serde_json::json!({
                "ok": true,
                "branch": name,
                "text": format!("this chat is on `{name}`, forked from `{from}`")
            }))
        }
        "merge" | "rebase" => {
            let other = if body.op == "merge" {
                body.from.trim()
            } else {
                body.onto.trim()
            };
            if current.trim().is_empty() {
                return Json(serde_json::json!({
                    "ok": false,
                    "text": "fork a branch for this chat before merging or rebasing"
                }));
            }
            let root = match crate::sandbox::root(&st.cfg) {
                Ok(path) => path,
                Err(err) => return Json(serde_json::json!({ "ok": false, "text": err })),
            };
            let dest = crate::sandbox::worktree_dir(&root, &body.channel, thread);
            if let Err(err) = crate::sandbox::ensure_attached(&repo, current.trim(), &dest) {
                return Json(serde_json::json!({ "ok": false, "text": err }));
            }
            let result = if body.op == "merge" {
                crate::sandbox::merge_branch(&dest, other)
            } else {
                crate::sandbox::rebase_onto(&dest, other)
            };
            match result {
                Ok(text) => {
                    Json(serde_json::json!({ "ok": true, "branch": current, "text": text }))
                }
                Err(err) => {
                    Json(serde_json::json!({ "ok": false, "branch": current, "text": err }))
                }
            }
        }
        "use" => {
            let name = body.name.trim();
            if name.is_empty() {
                let _ = st.db.set_setting(&key, "").await;
                return Json(serde_json::json!({ "ok": true, "branch": "", "text": "" }));
            }
            if !crate::browse::branch_name_ok(name) {
                return Json(
                    serde_json::json!({ "ok": false, "text": "branch name is not usable" }),
                );
            }
            match crate::sandbox::list_branches(&repo) {
                Ok(branches) if !branches.iter().any(|one| one == name) => {
                    return Json(serde_json::json!({
                        "ok": false,
                        "text": format!("`{name}` is not a branch in this repository")
                    }));
                }
                Err(err) => return Json(serde_json::json!({ "ok": false, "text": err })),
                Ok(_) => {}
            }
            let attached = (|| {
                let root = crate::sandbox::root(&st.cfg)?;
                let dest = crate::sandbox::worktree_dir(&root, &body.channel, thread);
                crate::sandbox::ensure_attached(&repo, name, &dest)
            })();
            let _ = st.db.set_setting(&key, name).await;
            match attached {
                Ok(()) => Json(serde_json::json!({
                    "ok": true,
                    "branch": name,
                    "text": format!("this chat is on `{name}`")
                })),
                Err(err) => Json(serde_json::json!({
                    "ok": true,
                    "branch": name,
                    "text": format!("this chat records `{name}`, but the worktree was not updated: {err}")
                })),
            }
        }
        "apply" => {
            let name = body.name.trim();
            if name.is_empty() {
                return Json(serde_json::json!({
                    "ok": false,
                    "text": "pick a branch before approving"
                }));
            }
            let root = match crate::sandbox::root(&st.cfg) {
                Ok(path) => path,
                Err(err) => return Json(serde_json::json!({ "ok": false, "text": err })),
            };
            let dest = crate::sandbox::worktree_dir(&root, &body.channel, thread);
            match crate::sandbox::apply_approved(&repo, name, &dest, &body.diff) {
                Ok(text) => {
                    let _ = st.db.set_setting(&key, name).await;
                    Json(serde_json::json!({ "ok": true, "branch": name, "text": text }))
                }
                Err(err) => Json(serde_json::json!({ "ok": false, "branch": name, "text": err })),
            }
        }
        "compare" => match crate::sandbox::compare(&repo, body.left.trim(), body.right.trim()) {
            Ok(diff) => Json(serde_json::json!({ "ok": true, "diff": diff })),
            Err(err) => Json(serde_json::json!({ "ok": false, "text": err })),
        },
        "review" => {
            let branch = if body.name.trim().is_empty() {
                current.trim()
            } else {
                body.name.trim()
            };
            match crate::sandbox::review_patch(&repo, branch, &body.diff) {
                Ok(review) => Json(serde_json::json!({
                    "ok": review.apply_error.is_empty(),
                    "branch": branch,
                    "text": review.apply_error,
                    "files": review.files.iter().map(|file| serde_json::json!({
                        "path": file.path,
                        "before": file.before,
                        "after": file.after
                    })).collect::<Vec<_>>()
                })),
                Err(err) => Json(serde_json::json!({ "ok": false, "text": err })),
            }
        }
        _ => Json(serde_json::json!({ "ok": false, "text": "unknown git action" })),
    }
}

async fn store_deploy_note(
    st: &WebState,
    channel: &str,
    thread: &str,
    note: &str,
    public: bool,
) -> serde_json::Value {
    let text = note.trim();
    if text.is_empty() {
        return serde_json::json!({ "ok": false, "text": "there is no deploy note to store" });
    }
    let private_thread = st
        .db
        .thread_visibility(channel, thread)
        .await
        .unwrap_or_default()
        == "private";
    let stored = store_message(
        st,
        SessionMessage {
            channel_id: channel.to_string(),
            thread_id: thread.to_string(),
            seq: 0,
            author: "deploy".into(),
            content: text.chars().take(8_000).collect(),
            created_at_ms: 0,
        },
        public && !private_thread,
        "",
    )
    .await;
    serde_json::json!({ "ok": true, "seq": stored.seq, "text": stored.content })
}

#[derive(Deserialize)]
struct ThreadReadBody {
    channel: String,
    thread: String,
}

async fn handle_thread_read(
    State(st): State<Arc<WebState>>,
    Json(body): Json<ThreadReadBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    if body.thread == "main" || body.thread.trim().is_empty() {
        return Ok(Json(serde_json::json!({ "seq": 0 })));
    }
    let seq = st
        .db
        .mark_thread_read(&body.channel, &body.thread)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "seq": seq })))
}

async fn handle_share(
    State(st): State<Arc<WebState>>,
    Json(body): Json<ShareBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let origin = st.cfg.node.id.clone();
    let channel = body.channel.clone();
    let mut members = body.members;
    let messages = if body.messages.is_empty() {
        st.db
            .load_channel_messages(&channel)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .into_iter()
            .take(400)
            .map(|m| ShareMsg {
                thread_id: m.thread_id,
                seq: m.seq,
                author: m.author,
                content: m.content,
                created_at_ms: m.created_at_ms,
                deleted: false,
                edited_at_ms: 0,
            })
            .collect()
    } else {
        body.messages
    };
    let entries = if body.entries.is_empty() {
        snapshot_entries(&st, &channel).await
    } else {
        body.entries
    };
    let payload = ShareBody {
        channel: channel.clone(),
        origin_node: origin,
        members: members.split_off(0),
        messages,
        entries,
        token_hash: String::new(),
    };
    let (token, token_hash) = crate::identity::new_token();
    let mut payload = payload;
    payload.token_hash = token_hash.clone();
    let listed = payload.members.join(",");
    if let Some(base) = mesh_base(&st.cfg) {
        let resp = signed_post(
            &st,
            &format!("{}/api/mesh/share", base.trim_end_matches('/')),
            "share",
            &[&payload.channel, &payload.origin_node, &listed, &token_hash],
            &payload,
        )
        .await?;
        if resp.status() == StatusCode::FORBIDDEN {
            return Err(StatusCode::FORBIDDEN);
        }
        if !resp.status().is_success() {
            warn!(status = %resp.status(), "hub rejected the share");
            return Err(StatusCode::BAD_GATEWAY);
        }
    }
    apply_share(&st, payload).await?;
    Ok(Json(serde_json::json!({ "token": token })))
}

#[derive(Deserialize)]
struct MsgBody {
    channel: String,
    #[serde(default)]
    thread: String,
    #[serde(default)]
    seq: u64,
    #[serde(default)]
    text: String,
    #[serde(default)]
    mode: String,
    #[serde(default)]
    name: String,
}

async fn handle_permalink(
    State(st): State<Arc<WebState>>,
    Json(body): Json<MsgBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let vis = channel_visibility(&st, &body.channel).await;
    if vis == "public" {
        return Ok(Json(serde_json::json!({ "public": true, "token": "" })));
    }
    let (token, hash) = crate::identity::new_token();
    st.db
        .add_invite(&body.channel, &hash)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "public": false, "token": token })))
}

async fn handle_message_debug(
    State(st): State<Arc<WebState>>,
    Query(q): Query<MsgBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let thread = if q.thread.is_empty() {
        "main"
    } else {
        &q.thread
    };
    st.db
        .message_record(&q.channel, thread, q.seq)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

async fn handle_message_delete(
    State(st): State<Arc<WebState>>,
    Json(body): Json<MsgBody>,
) -> Result<StatusCode, StatusCode> {
    let thread = if body.thread.is_empty() {
        "main".into()
    } else {
        body.thread
    };
    st.db
        .set_message_deleted(&body.channel, &thread, body.seq, true)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    publish_delete(&st, &body.channel, &thread, body.seq).await;
    Ok(StatusCode::OK)
}

async fn handle_message_edit(
    State(st): State<Arc<WebState>>,
    Json(body): Json<MsgBody>,
) -> Result<StatusCode, StatusCode> {
    let thread = if body.thread.is_empty() {
        "main".into()
    } else {
        body.thread.clone()
    };
    let record = st
        .db
        .message_record(&body.channel, &thread, body.seq)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    let _ = record;
    st.db
        .rewrite_message(&body.channel, &thread, body.seq, &body.text)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    let edited_at_ms = now_ms();
    let _ = st
        .db
        .merge_message_detail(
            &body.channel,
            &thread,
            body.seq,
            serde_json::json!({ "edited_at_ms": edited_at_ms, "actions": ["edit"] }),
        )
        .await;
    publish_edit(
        &st,
        &body.channel,
        &thread,
        body.seq,
        &body.text,
        edited_at_ms,
    )
    .await;
    Ok(StatusCode::OK)
}

async fn handle_clone_channel(
    State(st): State<Arc<WebState>>,
    Json(body): Json<MsgBody>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let thread = if body.thread.is_empty() {
        "main".into()
    } else {
        body.thread.clone()
    };
    let name = body.name.trim();
    if storage_name(name).is_err() || name == "general" {
        return Err(StatusCode::BAD_REQUEST);
    }
    let source = match st
        .db
        .get_channel(&body.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    {
        Some(row) => row,
        None => ChannelRow {
            name: body.channel.clone(),
            visibility: channel_visibility(&st, &body.channel).await,
            namespace: body.channel.clone(),
            origin_node: st.cfg.node.id.clone(),
            context_namespaces: vec![body.channel.clone()],
            updated_at_ms: 0,
        },
    };
    let msgs = st
        .db
        .load_thread(&body.channel, &thread, 500)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let kept: Vec<_> = msgs
        .into_iter()
        .filter(|msg| {
            if body.mode == "until" {
                msg.seq <= body.seq
            } else {
                msg.seq >= body.seq
            }
        })
        .collect();
    let mut namespaces = source.context_namespaces.clone();
    if !namespaces.iter().any(|ns| ns == &body.channel) {
        namespaces.insert(0, body.channel.clone());
    }
    if !namespaces.iter().any(|ns| ns == name) {
        namespaces.insert(0, name.to_string());
    }
    let visibility = if source.visibility == "shared" {
        "shared"
    } else {
        "private"
    };
    st.db
        .upsert_channel(&ChannelRow {
            name: name.to_string(),
            visibility: visibility.into(),
            namespace: name.to_string(),
            origin_node: st.cfg.node.id.clone(),
            context_namespaces: namespaces,
            updated_at_ms: 0,
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if visibility == "shared" {
        let members = st.db.list_members(&body.channel).await.unwrap_or_default();
        let rows = members
            .into_iter()
            .map(|node| (node, "member".into(), "active".into()))
            .collect::<Vec<_>>();
        let _ = st.db.set_members(name, &rows).await;
    }
    for (idx, msg) in kept.iter().enumerate() {
        let _ = st
            .db
            .append_message(&SessionMessage {
                channel_id: name.to_string(),
                thread_id: "main".into(),
                seq: (idx as u64) + 1,
                author: msg.author.clone(),
                content: msg.content.clone(),
                created_at_ms: msg.created_at_ms,
            })
            .await;
    }
    Ok(Json(serde_json::json!({
        "channel": name,
        "thread": "main",
        "seq": 1
    })))
}

pub async fn publish_shared_outlines(st: Arc<WebState>) {
    let Ok(rows) = st.db.list_channel_rows().await else {
        return;
    };
    for row in rows {
        if row.visibility != "shared" && row.visibility != "public" {
            continue;
        }
        let entries = snapshot_entries(&st, &row.name).await;
        if entries.is_empty() {
            continue;
        }
        push_entries(&st, &row.name, &entries).await;
    }
}

async fn push_entries(st: &WebState, channel: &str, entries: &[ShareEntry]) {
    let Some(base) = mesh_base(&st.cfg) else {
        for entry in entries {
            let _ = st.db.upsert_proto(&entry_proto(st, entry), false).await;
        }
        return;
    };
    let _ = signed_post(
        st,
        &format!(
            "{}/api/mesh/context?channel={}",
            base.trim_end_matches('/'),
            urlencoding(channel)
        ),
        "context",
        &[channel],
        &entries,
    )
    .await;
}

fn entry_proto(st: &WebState, entry: &ShareEntry) -> ContextEntry {
    ContextEntry {
        id: entry.id.clone(),
        namespace: entry.namespace.clone(),
        entry_type: entry.entry_type,
        source_path: entry.source_path.clone(),
        content: entry.content.clone(),
        content_hash: entry.content_hash.clone(),
        embedding: vec![],
        updated_at_ms: now_ms(),
        origin_node: st.cfg.node.id.clone(),
        meta: Default::default(),
    }
}

fn set_live(st: &WebState, channel: &str, kind: &str, until: i64) {
    if let Ok(mut map) = st.live.lock() {
        map.insert(channel.to_string(), (kind.to_string(), until));
    }
}

fn clear_live(st: &WebState, channel: &str) {
    if let Ok(mut map) = st.live.lock() {
        map.remove(channel);
    }
}

struct LiveClear {
    st: Arc<WebState>,
    channel: String,
}

impl Drop for LiveClear {
    fn drop(&mut self) {
        clear_live(&self.st, &self.channel);
    }
}

async fn display_name(st: &WebState) -> String {
    let alias = st.db.get_setting("alias").await.unwrap_or_default();
    let alias = clean_alias(&alias);
    if alias.is_empty() {
        st.cfg.node.id.clone()
    } else {
        alias
    }
}

fn clean_alias(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| *c != '/' && !c.is_control())
        .take(40)
        .collect::<String>()
        .trim()
        .to_string()
}

async fn open_reply_thread(
    st: &WebState,
    channel: &str,
    parent: &SessionMessage,
    sync_hub: bool,
) -> String {
    let name = format!("m{}", parent.seq);
    if st
        .db
        .load_thread(channel, &name, 1)
        .await
        .map(|rows| !rows.is_empty())
        .unwrap_or(false)
    {
        return name;
    }
    let _ = st.db.set_thread_visibility(channel, &name, "inherit").await;
    let copy = SessionMessage {
        thread_id: name.clone(),
        seq: 0,
        ..parent.clone()
    };
    let _ = store_message(st, copy, sync_hub, "").await;
    name
}

async fn high_water(st: &WebState, name: &str) -> i64 {
    let local = st.db.max_seq(name).await.unwrap_or(0);
    let remote = if mesh_base(&st.cfg).is_some() {
        fetch_mesh(&st.cfg, &st.cfg.node.id)
            .await
            .and_then(|mesh| mesh.activity.get(name).copied())
            .unwrap_or(0)
    } else if matches!(st.cfg.node.mode, NodeMode::Master) {
        st.db
            .activity()
            .await
            .ok()
            .and_then(|rows| rows.into_iter().find(|(n, _)| n == name).map(|(_, s)| s))
            .unwrap_or(0)
    } else {
        0
    };
    local.max(remote)
}

async fn fetch_remote_live(cfg: &AppConfig, base: &str) -> Option<HashMap<String, String>> {
    let client = hub_client(cfg, 4);
    client
        .get(format!("{}/api/mesh/live", base.trim_end_matches('/')))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()
}

async fn apply_synced(st: &WebState, channel: &str, msg: ShareMsg) {
    let thread = msg.thread_id.clone();
    let _ = st
        .db
        .append_message(&SessionMessage {
            channel_id: channel.to_string(),
            thread_id: thread.clone(),
            seq: msg.seq,
            author: msg.author,
            content: msg.content,
            created_at_ms: msg.created_at_ms,
        })
        .await;
    if msg.deleted {
        let _ = st
            .db
            .set_message_deleted(channel, &thread, msg.seq, true)
            .await;
    }
    if msg.edited_at_ms > 0 {
        let detail = serde_json::json!({ "edited_at_ms": msg.edited_at_ms }).to_string();
        let _ = st
            .db
            .save_message_detail(channel, &thread, msg.seq, &detail)
            .await;
    }
}

fn share_entry(entry: ContextEntry) -> ShareEntry {
    ShareEntry {
        id: entry.id,
        namespace: entry.namespace,
        source_path: entry.source_path,
        content: entry.content.chars().take(8_000).collect(),
        content_hash: entry.content_hash,
        entry_type: entry.entry_type,
    }
}

async fn snapshot_entries(st: &WebState, channel: &str) -> Vec<ShareEntry> {
    let mut entries = Vec::new();
    if let Ok(rows) = st.db.load_entries(Some(channel)).await {
        for entry in rows.into_iter().take(40) {
            entries.push(share_entry(entry));
        }
    }
    let namespaces = st
        .db
        .get_channel(channel)
        .await
        .ok()
        .flatten()
        .map(|row| row.context_namespaces)
        .filter(|names| !names.is_empty())
        .unwrap_or_else(|| vec![channel.to_string()]);
    for ns in namespaces {
        let Some(dir) = project_dir(&st.cfg, &ns) else {
            continue;
        };
        let outline = project_outline(&st.cfg, dir.clone()).await;
        if !outline.is_empty() {
            entries.push(ShareEntry {
                id: blake3::hash(format!("outline:{ns}").as_bytes())
                    .to_hex()
                    .to_string(),
                namespace: ns.clone(),
                source_path: "_xmesh/outline.md".into(),
                content: outline.chars().take(28_000).collect(),
                content_hash: String::new(),
                entry_type: EntryType::Pinned as i32,
            });
        }
        let origin = st.cfg.node.id.clone();
        let ns_scan = ns.clone();
        if let Ok(Ok(files)) =
            tokio::task::spawn_blocking(move || scan_workdir(&dir, &ns_scan, &origin)).await
        {
            for entry in files.into_iter().take(40) {
                if entries.len() >= 80 {
                    break;
                }
                entries.push(share_entry(entry));
            }
        }
    }
    entries
}

async fn pull_remote_entries(st: &WebState, channel: &str) {
    let Some(base) = mesh_base(&st.cfg) else {
        return;
    };
    let client = hub_client(&st.cfg, 8);
    let rows: Vec<ShareEntry> = match client
        .get(format!("{}/api/mesh/context", base.trim_end_matches('/')))
        .query(&[("node_id", st.cfg.node.id.as_str()), ("channel", channel)])
        .send()
        .await
    {
        Ok(resp) => resp.json().await.unwrap_or_default(),
        Err(_) => return,
    };
    for entry in rows {
        let _ = st
            .db
            .upsert_proto(
                &ContextEntry {
                    id: entry.id,
                    namespace: entry.namespace,
                    entry_type: entry.entry_type,
                    source_path: entry.source_path,
                    content: entry.content,
                    content_hash: entry.content_hash,
                    embedding: vec![],
                    updated_at_ms: now_ms(),
                    origin_node: st.cfg.node.id.clone(),
                    meta: Default::default(),
                },
                false,
            )
            .await;
    }
}

async fn http_append(st: &WebState, msg: &SessionMessage) -> Option<SessionMessage> {
    let base = mesh_base(&st.cfg)?;
    let payload = ShareMsg {
        thread_id: msg.thread_id.clone(),
        seq: msg.seq,
        author: msg.author.clone(),
        content: msg.content.clone(),
        created_at_ms: msg.created_at_ms,
        deleted: false,
        edited_at_ms: 0,
    };
    let resp = signed_post(
        st,
        &format!(
            "{}/api/mesh/append?channel={}",
            base.trim_end_matches('/'),
            urlencoding(&msg.channel_id)
        ),
        "append",
        &[&msg.channel_id, &msg.thread_id, &msg.author, &msg.content],
        &payload,
    )
    .await
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: ShareMsg = resp.json().await.ok()?;
    Some(SessionMessage {
        channel_id: msg.channel_id.clone(),
        thread_id: body.thread_id,
        seq: body.seq,
        author: body.author,
        content: body.content,
        created_at_ms: body.created_at_ms,
    })
}

fn urlencoding(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

async fn publish_edit(
    st: &WebState,
    channel: &str,
    thread: &str,
    seq: u64,
    text: &str,
    edited_at_ms: i64,
) {
    if let Some(base) = mesh_base(&st.cfg) {
        let payload = ShareMsg {
            thread_id: thread.into(),
            seq,
            author: String::new(),
            content: text.into(),
            created_at_ms: 0,
            deleted: false,
            edited_at_ms,
        };
        let _ = signed_post(
            st,
            &format!(
                "{}/api/mesh/edit?channel={}",
                base.trim_end_matches('/'),
                urlencoding(channel)
            ),
            "edit",
            &[channel, thread, &seq.to_string(), text],
            &payload,
        )
        .await;
    }
    if let Ok(Some(link)) = st.db.get_p2p(channel).await {
        let msg = SessionMessage {
            channel_id: channel.into(),
            thread_id: thread.into(),
            seq,
            author: String::new(),
            content: text.into(),
            created_at_ms: 0,
        };
        push_one(&link, &msg, false, edited_at_ms).await;
    }
}

async fn publish_delete(st: &WebState, channel: &str, thread: &str, seq: u64) {
    if let Some(base) = mesh_base(&st.cfg) {
        let payload = ShareMsg {
            thread_id: thread.into(),
            seq,
            author: String::new(),
            content: String::new(),
            created_at_ms: 0,
            deleted: true,
            edited_at_ms: 0,
        };
        let _ = signed_post(
            st,
            &format!(
                "{}/api/mesh/delete?channel={}",
                base.trim_end_matches('/'),
                urlencoding(channel)
            ),
            "delete",
            &[channel, thread, &seq.to_string()],
            &payload,
        )
        .await;
    }
    if let Ok(Some(link)) = st.db.get_p2p(channel).await {
        let msg = SessionMessage {
            channel_id: channel.into(),
            thread_id: thread.into(),
            seq,
            author: String::new(),
            content: String::new(),
            created_at_ms: 0,
        };
        push_one(&link, &msg, true, 0).await;
    }
}

async fn prefetch_pages(st: &WebState, prompt: &str) -> String {
    let mut out = String::new();
    for url in crate::browse::urls_in(prompt) {
        let page = run_lookup(
            st,
            "",
            "main",
            &[],
            &crate::browse::Lookup {
                kind: "fetch".into(),
                query: url.clone(),
            },
            "",
            &crate::tools::session_tools(
                crate::tools::ProviderClass::Cloud,
                "private",
                None,
                false,
                false,
                &[],
                false,
            ),
            "",
        )
        .await;
        out.push_str(&format!("\n### {url}\n{page}\n"));
    }
    out
}

async fn pin_round_tree(st: &WebState, channel: &str, thread: &str) -> String {
    let key = setting_key("br", &format!("{channel}\n{thread}"));
    let git_ref = st.db.get_setting(&key).await.unwrap_or_default();
    let git_ref = if git_ref.trim().is_empty() {
        "HEAD".to_string()
    } else {
        git_ref.trim().to_string()
    };
    let public = channel_is_public(st, channel).await;
    if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
        if let Some(oid) = crate::ir::tree_oid(&repo, &git_ref) {
            return oid;
        }
    }
    git_ref
}

async fn run_lookups(
    st: &WebState,
    channel: &str,
    thread: &str,
    entries: &[ContextEntry],
    tools: &[crate::browse::Lookup],
    cap: usize,
    local_timeout: std::time::Duration,
    remote_timeout: std::time::Duration,
    read_max: usize,
    ledger: &mut crate::tools::ToolLedger,
    tree_oid: &str,
    cancel: &tokio::sync::watch::Receiver<bool>,
    session: &crate::tools::SessionTools,
    seat: &str,
) -> (String, bool) {
    let mut out = String::new();
    let mut seen = HashSet::new();
    for tool in tools.iter().take(cap.max(1)) {
        if *cancel.borrow() {
            return (out, true);
        }
        let key = format!("{}:{}", tool.kind, tool.query);
        if !seen.insert(key) {
            out.push_str(&format!(
                "\n### {} {}\nalready answered in this turn\n",
                tool.kind, tool.query
            ));
            continue;
        }
        if let Some(stub) = ledger.peek(&tool.kind, &tool.query) {
            out.push_str(&format!("\n### {} {}\n{stub}\n", tool.kind, tool.query));
            continue;
        }
        let remote = matches!(tool.kind.as_str(), "web" | "fetch" | "rag");
        let sandbox_tool = matches!(tool.kind.as_str(), "check" | "exec" | "run_script");
        let wait = if sandbox_tool {
            if tool.kind == "check" {
                crate::exec_sandbox::verify_timeout(&st.cfg)
            } else {
                crate::exec_sandbox::exec_timeout(&st.cfg)
            }
        } else if remote {
            remote_timeout
        } else {
            local_timeout
        };
        let page = match tokio::time::timeout(
            wait,
            run_lookup(st, channel, thread, entries, tool, tree_oid, session, seat),
        )
        .await
        {
            Ok(text) => crate::exec_sandbox::truncate_head_tail(&text, read_max.max(1)),
            Err(_) => "tool timeout".into(),
        };
        ledger.remember(&tool.kind, &tool.query, &page);
        let label = match tool.kind.as_str() {
            "symbol" => "symbol",
            "grep" => "text",
            "rag" => "semantic",
            other => other,
        };
        let header = if tool.kind == "rag" {
            format!(
                "\n### {label} {}\nnearest chunks, not definitions\n{page}\n",
                tool.query
            )
        } else {
            format!("\n### {label} {}\n{page}\n", tool.query)
        };
        out.push_str(&header);
    }
    (out, false)
}

async fn bind_branch(st: &WebState, channel: &str, thread: &str, branch: &str) -> String {
    let branch = branch.trim();
    if !crate::browse::branch_name_ok(branch) {
        return "branch name is not usable".into();
    }
    let key = setting_key("br", &format!("{channel}\n{thread}"));
    if st.db.set_setting(&key, branch).await.is_err() {
        return "could not store the branch".into();
    }
    let public = channel_is_public(st, channel).await;
    let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) else {
        return format!("no repository is configured for `{channel}`");
    };
    let root = match crate::sandbox::root(&st.cfg) {
        Ok(path) => path,
        Err(err) => return err,
    };
    let dest = crate::sandbox::worktree_dir(&root, channel, thread);
    match crate::sandbox::ensure(&repo, branch, &dest) {
        Ok(()) => format!("this chat now reads `{branch}` from {}", dest.display()),
        Err(err) => format!("could not check out `{branch}`: {err}"),
    }
}

async fn session_for_turn(
    st: &WebState,
    channel: &str,
    model: &str,
    role_name: &str,
    role_seat: bool,
    ui_tools: bool,
) -> crate::tools::SessionTools {
    let visibility = channel_visibility(st, channel).await;
    refresh_cloud_models(st).await;
    let class = provider_class(st, model);
    let role = if role_seat { Some(role_name) } else { None };
    let mut interpreters = Vec::new();
    if st.sandbox.python3 {
        interpreters.push("python3".into());
    }
    if st.sandbox.sh {
        interpreters.push("sh".into());
    }
    let sandbox_tools =
        crate::tools::sandbox_tools_on(class, st.cfg.sandbox_tools_for(model), ui_tools);
    let mut session = crate::tools::session_tools(
        class,
        &visibility,
        role,
        st.sandbox.sandbox,
        !st.cfg.git.verify_command.is_empty(),
        &interpreters,
        sandbox_tools,
    );
    let public = visibility == "public";
    let has_repo = crate::sandbox::repo_for_channel(&st.cfg, channel, public).is_some();
    let knowledge_on =
        crate::knowledge::active(&st.cfg) && !crate::templates::freestyle_chat(channel, has_repo);
    crate::tools::enable_knowledge_tools(
        &mut session,
        channel,
        &visibility,
        role,
        class,
        knowledge_on,
    );
    session
}

async fn refresh_cloud_models(st: &WebState) {
    let Some(base) = master_http(&st.cfg) else {
        return;
    };
    let Some(remote) = fetch_hub_config(base).await else {
        return;
    };
    if let Ok(mut guard) = st.cloud_models.lock() {
        for choice in remote.models {
            let kind = choice.kind.trim().to_ascii_lowercase();
            if choice.cloud || kind == "gemini" || kind == "google" {
                guard.insert(choice.id);
            }
        }
    }
}

fn catalog_cloud(st: &WebState, choice: &ModelChoice) -> bool {
    let kind = choice.kind.trim().to_ascii_lowercase();
    if kind == "gemini" || kind == "google" {
        return true;
    }
    if choice.id.starts_with("gemini/") || choice.id.starts_with("google/") {
        return true;
    }
    provider_class(st, &choice.id) == crate::tools::ProviderClass::Cloud
}

fn provider_class(st: &WebState, model: &str) -> crate::tools::ProviderClass {
    if st
        .cloud_models
        .lock()
        .ok()
        .is_some_and(|guard| guard.contains(model))
    {
        return crate::tools::ProviderClass::Cloud;
    }
    let (provider_id, _) = model.split_once('/').unwrap_or(("", model));
    if !provider_id.is_empty() && provider_id != st.cfg.node.id {
        if let Ok(loads) = st.loads.lock() {
            if loads.get(provider_id).is_some_and(|host| {
                host.exported.iter().any(|id| id == model) || host.node == provider_id
            }) {
                return crate::tools::ProviderClass::MeshPeer;
            }
        }
        if st
            .cfg
            .models
            .providers
            .iter()
            .all(|provider| provider.id != provider_id)
        {
            return crate::tools::ProviderClass::MeshPeer;
        }
    }
    let provider = st.cfg.models.providers.iter().find(|provider| {
        provider.id == provider_id
            || (provider_id.is_empty()
                && (provider.chat_model == model
                    || provider.models.iter().any(|name| name == model)))
    });
    let Some(provider) = provider else {
        if model.starts_with("gemini/") || model.starts_with("google/") {
            return crate::tools::ProviderClass::Cloud;
        }
        return crate::tools::ProviderClass::NodeLocal;
    };
    let kind = provider.kind.trim().to_ascii_lowercase();
    if kind == "gemini" || kind == "google" || provider.base_url.starts_with("https://") {
        return crate::tools::ProviderClass::Cloud;
    }
    if kind == "script" {
        if provider.base_url.starts_with("https://") {
            return crate::tools::ProviderClass::Cloud;
        }
        return crate::tools::ProviderClass::NodeLocal;
    }
    let base = provider.base_url.to_ascii_lowercase();
    if base.contains("127.0.0.1")
        || base.contains("localhost")
        || base.contains("[::1]")
        || kind == "ollama"
        || provider.id == "hermes"
    {
        crate::tools::ProviderClass::NodeLocal
    } else if base.starts_with("http://") {
        crate::tools::ProviderClass::Cloud
    } else {
        crate::tools::ProviderClass::NodeLocal
    }
}

async fn candidate_patch(st: &WebState, channel: &str, thread: &str) -> String {
    if let Ok(map) = st.patch_audit.lock() {
        if let Some(live) = map.get(&crate::patch_audit::live_key(channel, thread)) {
            if live.active {
                return live.candidate.clone();
            }
        }
    }
    let Ok(history) = st.db.load_thread(channel, thread, 80).await else {
        return String::new();
    };
    let mut last = String::new();
    for message in history {
        let found = diff_fence(&message.content);
        if !found.trim().is_empty() {
            last = found;
        }
    }
    last
}

fn diff_fence(text: &str) -> String {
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
        rest = crate::text::from(body, close.saturating_add(3).min(body.len()));
    }
    last
}

async fn run_registry_tool(
    st: &WebState,
    channel: &str,
    thread: &str,
    lookup: &crate::browse::Lookup,
    tree_oid: &str,
    session: &crate::tools::SessionTools,
) -> String {
    let canonical = lookup.kind.as_str();
    if !session.enabled.iter().any(|name| name == canonical) {
        let reason = if canonical == "check" && !session.check_registered {
            "check is unavailable: git.verify_command is not configured"
        } else {
            "not enabled for this seat, provider, or node"
        };
        return crate::tools::unavailable_body(canonical, reason, session);
    }
    let public = channel_is_public(st, channel).await;
    let repo = crate::sandbox::repo_for_channel(&st.cfg, channel, public);
    let git_ref = if tree_oid.trim().is_empty() {
        "HEAD"
    } else {
        tree_oid.trim()
    };
    match lookup.kind.as_str() {
        "list_files" | "git_diff" | "check" if repo.is_none() => {
            "no repository is configured on this node. exec and run_script still run in the sandbox."
                .into()
        }
        "list_files" => {
            let repo = repo.expect("repository checked");
            crate::exec_sandbox::list_tree(&repo, git_ref, &lookup.query).unwrap_or_else(|err| err)
        }
        "git_diff" => {
            let repo = repo.expect("repository checked");
            let patch = candidate_patch(st, channel, thread).await;
            crate::exec_sandbox::diff_against_patch(&repo, git_ref, &patch, &lookup.query)
                .unwrap_or_else(|err| err)
        }
        "check" | "exec" | "run_script" => {
            run_sandbox_tool(
                st,
                repo.as_deref(),
                git_ref,
                channel,
                thread,
                lookup,
                session,
            )
            .await
        }
        _ => "unknown registry tool".into(),
    }
}

async fn run_sandbox_tool(
    st: &WebState,
    repo: Option<&Path>,
    tree_oid: &str,
    channel: &str,
    thread: &str,
    lookup: &crate::browse::Lookup,
    session: &crate::tools::SessionTools,
) -> String {
    if !st.sandbox.sandbox {
        return crate::tools::unavailable_body(&lookup.kind, "sandbox probe failed", session);
    }
    let patch = candidate_patch(st, channel, thread).await;
    let cfg = st.cfg.clone();
    let repo = repo.map(Path::to_path_buf);
    let tree_oid = tree_oid.to_string();
    let kind = lookup.kind.clone();
    let query = lookup.query.clone();
    let verify = st.cfg.git.verify_command.clone();
    let interpreters = session.interpreters.clone();
    let allow_net = session.allow_net;
    let timeout = if kind == "check" {
        crate::exec_sandbox::verify_timeout(&st.cfg)
    } else {
        crate::exec_sandbox::exec_timeout(&st.cfg)
    };
    let read_max = crate::tools::knobs_for(&st.cfg, "").read_max_chars as usize;
    match tokio::task::spawn_blocking(move || {
        sandbox_blocking(
            &cfg,
            repo.as_deref(),
            &tree_oid,
            &kind,
            &query,
            &patch,
            &verify,
            &interpreters,
            timeout,
            read_max,
            allow_net,
        )
    })
    .await
    {
        Ok(text) => text,
        Err(err) => format!("sandbox task failed: {err}"),
    }
}

fn sandbox_blocking(
    cfg: &AppConfig,
    repo: Option<&Path>,
    tree_oid: &str,
    kind: &str,
    query: &str,
    patch: &str,
    verify: &[String],
    interpreters: &[String],
    timeout: std::time::Duration,
    read_max: usize,
    allow_net: bool,
) -> String {
    if kind == "check" && verify.is_empty() {
        return "check is unavailable: git.verify_command is not configured".into();
    }
    if kind == "check" && repo.is_none() {
        return "no repository is configured on this node. exec and run_script still run in the sandbox."
            .into();
    }
    let script = if kind == "run_script" {
        match crate::exec_sandbox::script_ready(query, interpreters) {
            Ok(ready) => Some(ready),
            Err(err) => return err,
        }
    } else {
        None
    };
    let run = match crate::exec_sandbox::start_run(cfg) {
        Ok(run) => run,
        Err(err) => return err,
    };
    if let Some(repo) = repo {
        if let Err(err) = crate::exec_sandbox::checkout_tree(repo, tree_oid, &run.work) {
            return err;
        }
        if let Err(err) = crate::exec_sandbox::apply_patch(&run.work, patch) {
            return err;
        }
    }
    let (argv, script_path) = match kind {
        "check" => (verify.to_vec(), None),
        "exec" => (
            vec![
                crate::exec_sandbox::sh_bin().into(),
                "-c".into(),
                query.to_string(),
            ],
            None,
        ),
        "run_script" => {
            let Some((interpreter, code)) = script else {
                return "run_script interpreter must be python3 or sh".into();
            };
            let path = match crate::exec_sandbox::write_script(&run, &code) {
                Ok(path) => path,
                Err(err) => return err,
            };
            let bin = if interpreter == "python3" {
                crate::exec_sandbox::python_bin()
            } else {
                crate::exec_sandbox::sh_bin()
            };
            (vec![bin.into(), "/tmp/otsn_script".into()], Some(path))
        }
        _ => return "unknown sandbox tool".into(),
    };
    match crate::exec_sandbox::run_argv(
        &run,
        &argv,
        timeout,
        read_max,
        script_path.as_deref(),
        allow_net,
    ) {
        Ok(outcome) => {
            let mut body = format!("exit {}\n{}", outcome.exit_code, outcome.output);
            if outcome.timed_out {
                body = "sandbox timeout".into();
            }
            body
        }
        Err(err) => err,
    }
}

async fn run_lookup(
    st: &WebState,
    channel: &str,
    thread: &str,
    entries: &[ContextEntry],
    lookup: &crate::browse::Lookup,
    tree_oid: &str,
    session: &crate::tools::SessionTools,
    seat: &str,
) -> String {
    if matches!(
        lookup.kind.as_str(),
        "knowledge_search" | "propose_knowledge"
    ) {
        return run_knowledge_tool(st, channel, lookup, session, seat).await;
    }
    if matches!(
        lookup.kind.as_str(),
        "list_files" | "git_diff" | "check" | "exec" | "run_script"
    ) {
        return run_registry_tool(st, channel, thread, lookup, tree_oid, session).await;
    }
    let git_ref = if tree_oid.trim().is_empty() {
        "HEAD"
    } else {
        tree_oid.trim()
    };
    if lookup.kind == "read" && tree_oid.trim().is_empty() {
        if let Ok(guard) = st.ir_spans.lock() {
            if let Some(spans) = guard.get(channel) {
                if let Some(hit) = crate::ir::span_hit(spans, &lookup.query) {
                    return hit;
                }
            }
        }
    }
    if lookup.kind == "read" || lookup.kind == "grep" || lookup.kind == "symbol" {
        let key = setting_key("br", &format!("{channel}\n{thread}"));
        if let Ok(branch) = st.db.get_setting(&key).await {
            if !branch.trim().is_empty() {
                if let Ok(root) = crate::sandbox::root(&st.cfg) {
                    let dir = crate::sandbox::worktree_dir(&root, channel, thread);
                    if dir.is_dir() {
                        let hit = if lookup.kind == "read" {
                            crate::sandbox::read_file(&dir, &lookup.query)
                        } else if lookup.kind == "symbol" {
                            crate::sandbox::symbol_tree(&dir, &lookup.query)
                        } else {
                            crate::sandbox::grep_tree(&dir, &lookup.query)
                        };
                        if let Some(text) = hit {
                            return text;
                        }
                    }
                }
            }
        }
    }
    if lookup.kind == "symbol" {
        let public = channel_is_public(st, channel).await;
        if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
            if let Some(text) = crate::ir::symbol_search(&repo, git_ref, &lookup.query) {
                return text;
            }
        }
        let mut hits = Vec::new();
        let needle = lookup.query.to_ascii_lowercase();
        for entry in entries {
            let path = entry.source_path.to_ascii_lowercase();
            if path.contains(&needle) {
                hits.push(format!("{}: path", entry.source_path));
            }
            if hits.len() >= 40 {
                break;
            }
        }
        if !hits.is_empty() {
            return format!("symbol hits\n{}", hits.join("\n"));
        }
    }
    if lookup.kind == "grep" {
        let public = channel_is_public(st, channel).await;
        if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
            if let Some(text) = crate::ir::grep_repo(&repo, git_ref, &lookup.query) {
                return text;
            }
        } else if let Some(base) = master_http(&st.cfg) {
            if let Some(text) = fetch_ir_grep(base, channel, git_ref, &lookup.query).await {
                return text;
            }
        }
    }
    if lookup.kind == "read" {
        let public = channel_is_public(st, channel).await;
        if let Some(repo) = crate::sandbox::repo_for_channel(&st.cfg, channel, public) {
            if let Some(text) = crate::ir::read_range(
                &repo,
                git_ref,
                spec_path(&lookup.query),
                spec_start(&lookup.query),
                spec_end(&lookup.query),
            ) {
                return text;
            }
        } else if let Some(base) = master_http(&st.cfg) {
            if let Some(text) = fetch_ir_text(base, channel, git_ref, &lookup.query).await {
                return text;
            }
        }
    }
    if lookup.kind == "rag" {
        let url = st.cfg.mcp.code_rag_url.trim();
        if url.is_empty() {
            return "code rag is not configured".into();
        }
        return crate::code_rag::search(url, &lookup.query, channel)
            .await
            .unwrap_or_else(|_| "semantic search unavailable".into());
    }
    match lookup.kind.as_str() {
        "read" => return repo_read(entries, channel, &lookup.query),
        "grep" => return repo_grep(entries, channel, &lookup.query),
        _ => {}
    }
    if let Some(base) = master_http(&st.cfg) {
        if let Some(text) = remote_lookup(base, lookup).await {
            return text;
        }
    }
    crate::browse::run(lookup, &st.cfg.browse.searx_url)
        .await
        .unwrap_or_else(|err| format!("lookup failed: {err}"))
}

async fn remote_lookup(base: &str, lookup: &crate::browse::Lookup) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .build()
        .ok()?;
    let resp = client
        .post(format!("{}/api/internal/web", base.trim_end_matches('/')))
        .json(&serde_json::json!({ "kind": lookup.kind, "query": lookup.query }))
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    body.get("text")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

#[derive(Deserialize)]
struct WebBody {
    #[serde(default)]
    kind: String,
    #[serde(default)]
    query: String,
}

async fn handle_internal_web(
    State(st): State<Arc<WebState>>,
    Json(body): Json<WebBody>,
) -> Json<serde_json::Value> {
    let lookup = crate::browse::Lookup {
        kind: if body.kind == "fetch" {
            "fetch".into()
        } else {
            "web".into()
        },
        query: body.query,
    };
    let text = crate::browse::run(&lookup, &st.cfg.browse.searx_url)
        .await
        .unwrap_or_else(|err| format!("lookup failed: {err}"));
    Json(serde_json::json!({ "text": text }))
}

async fn handle_neighbors(State(st): State<Arc<WebState>>) -> Json<Vec<crate::discover::Neighbor>> {
    let rows = st.neighbors.lock().map(|g| g.clone()).unwrap_or_default();
    Json(rows)
}

#[derive(Serialize, Deserialize)]
struct TypingBody {
    channel: String,
    #[serde(default)]
    kind: String,
}

async fn handle_typing(
    State(st): State<Arc<WebState>>,
    Json(body): Json<TypingBody>,
) -> StatusCode {
    if body.kind.is_empty() {
        clear_live(&st, &body.channel);
    } else {
        set_live(&st, &body.channel, &body.kind, now_ms() + 6_000);
    }
    if let Some(base) = mesh_base(&st.cfg) {
        let _ = signed_post(
            &st,
            &format!("{}/api/mesh/typing", base.trim_end_matches('/')),
            "typing",
            &[&body.channel, &body.kind],
            &body,
        )
        .await;
    }
    StatusCode::OK
}

async fn handle_mesh_typing(
    State(st): State<Arc<WebState>>,
    Json(body): Json<TypingBody>,
) -> StatusCode {
    if body.kind.is_empty() {
        clear_live(&st, &body.channel);
    } else {
        set_live(&st, &body.channel, &body.kind, now_ms() + 6_000);
    }
    StatusCode::OK
}

async fn handle_mesh_live(State(st): State<Arc<WebState>>) -> Json<HashMap<String, String>> {
    let now = now_ms();
    let rows = st
        .live
        .lock()
        .map(|map| {
            map.iter()
                .filter(|(_, (_, until))| *until > now)
                .map(|(name, (kind, _))| (name.clone(), kind.clone()))
                .collect()
        })
        .unwrap_or_default();
    Json(rows)
}

#[derive(Deserialize)]
struct NodeChannelQuery {
    #[serde(default)]
    node_id: String,
    #[serde(default)]
    channel: String,
}

async fn member_or_public(st: &WebState, channel: &str, node_id: &str) -> Result<(), StatusCode> {
    let Some(row) = st
        .db
        .get_channel(channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    if row.visibility == "private" {
        return Err(StatusCode::FORBIDDEN);
    }
    if row.visibility == "shared" {
        let member = st
            .db
            .member_state(channel, node_id)
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        if member.is_none() {
            return Err(StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

async fn handle_mesh_context(
    State(st): State<Arc<WebState>>,
    Query(q): Query<NodeChannelQuery>,
) -> Result<Json<Vec<ShareEntry>>, StatusCode> {
    member_or_public(&st, &q.channel, &q.node_id).await?;
    let mut names = st
        .db
        .get_channel(&q.channel)
        .await
        .ok()
        .flatten()
        .map(|row| row.context_namespaces)
        .unwrap_or_default();
    if !names.iter().any(|ns| ns == &q.channel) {
        names.push(q.channel.clone());
    }
    let mut out = Vec::new();
    for ns in names {
        if let Ok(rows) = st.db.load_entries(Some(&ns)).await {
            for entry in rows {
                if out.len() >= 80 {
                    break;
                }
                out.push(share_entry(entry));
            }
        }
    }
    Ok(Json(out))
}

async fn handle_mesh_context_put(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<NodeChannelQuery>,
    Json(entries): Json<Vec<ShareEntry>>,
) -> Result<StatusCode, StatusCode> {
    let node = header_node(&st, &headers);
    member_or_public(&st, &q.channel, &node).await?;
    for entry in entries.into_iter().take(80) {
        let _ = st.db.upsert_proto(&entry_proto(&st, &entry), false).await;
    }
    Ok(StatusCode::OK)
}

async fn handle_mesh_append(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<NodeChannelQuery>,
    Json(body): Json<ShareMsg>,
) -> Result<Json<ShareMsg>, StatusCode> {
    let node = header_node(&st, &headers);
    member_or_public(&st, &q.channel, &node).await?;
    let stored = st
        .db
        .append_public_message(&SessionMessage {
            channel_id: q.channel,
            thread_id: body.thread_id,
            seq: body.seq,
            author: body.author,
            content: body.content,
            created_at_ms: body.created_at_ms,
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    Ok(Json(ShareMsg {
        thread_id: stored.thread_id,
        seq: stored.seq,
        author: stored.author,
        content: stored.content,
        created_at_ms: stored.created_at_ms,
        deleted: false,
        edited_at_ms: 0,
    }))
}

async fn handle_mesh_edit(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<NodeChannelQuery>,
    Json(body): Json<ShareMsg>,
) -> Result<StatusCode, StatusCode> {
    let node = header_node(&st, &headers);
    member_or_public(&st, &q.channel, &node).await?;
    st.db
        .rewrite_message(&q.channel, &body.thread_id, body.seq, &body.content)
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if body.edited_at_ms > 0 {
        let detail = serde_json::json!({ "edited_at_ms": body.edited_at_ms }).to_string();
        let _ = st
            .db
            .save_message_detail(&q.channel, &body.thread_id, body.seq, &detail)
            .await;
    }
    Ok(StatusCode::OK)
}

async fn handle_mesh_delete(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<NodeChannelQuery>,
    Json(body): Json<ShareMsg>,
) -> Result<StatusCode, StatusCode> {
    let node = header_node(&st, &headers);
    member_or_public(&st, &q.channel, &node).await?;
    st.db
        .set_message_deleted(&q.channel, &body.thread_id, body.seq, true)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::OK)
}

fn header_node(st: &WebState, headers: &HeaderMap) -> String {
    headers
        .get("x-xmesh-node")
        .and_then(|v| v.to_str().ok())
        .unwrap_or(&st.cfg.node.id)
        .to_string()
}

#[derive(Deserialize)]
struct P2pOpen {
    peer_base: String,
    peer_name: String,
}

#[derive(Serialize, Deserialize)]
struct P2pHello {
    channel: String,
    token: String,
    from_name: String,
    from_base: String,
}

#[derive(Deserialize)]
struct P2pPush {
    token: String,
    channel: String,
    #[serde(default)]
    messages: Vec<ShareMsg>,
}

async fn handle_p2p_open(
    State(st): State<Arc<WebState>>,
    Json(body): Json<P2pOpen>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let peer_name = body.peer_name.trim();
    if peer_name.is_empty() || storage_name(peer_name).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let channel = format!("p2p-{peer_name}");
    let (token, _) = crate::identity::new_token();
    let base = body.peer_base.trim_end_matches('/').to_string();
    let hello = P2pHello {
        channel: channel.clone(),
        token: token.clone(),
        from_name: st.cfg.node.id.clone(),
        from_base: local_http_base(&st),
    };
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    let resp = client
        .post(format!("{base}/api/p2p/hello"))
        .json(&hello)
        .send()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?;
    if !resp.status().is_success() {
        return Err(StatusCode::BAD_GATEWAY);
    }
    st.db
        .upsert_channel(&ChannelRow {
            name: channel.clone(),
            visibility: "private".into(),
            namespace: channel.clone(),
            origin_node: st.cfg.node.id.clone(),
            context_namespaces: vec![channel.clone()],
            updated_at_ms: 0,
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    st.db
        .put_p2p(&channel, &base, peer_name, &token)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({ "channel": channel })))
}

async fn handle_p2p_hello(
    State(st): State<Arc<WebState>>,
    Json(body): Json<P2pHello>,
) -> Result<StatusCode, StatusCode> {
    if storage_name(&body.channel).is_err() {
        return Err(StatusCode::BAD_REQUEST);
    }
    st.db
        .upsert_channel(&ChannelRow {
            name: body.channel.clone(),
            visibility: "private".into(),
            namespace: body.channel.clone(),
            origin_node: body.from_name.clone(),
            context_namespaces: vec![body.channel.clone()],
            updated_at_ms: 0,
        })
        .await
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    st.db
        .put_p2p(
            &body.channel,
            body.from_base.trim_end_matches('/'),
            &body.from_name,
            &body.token,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(StatusCode::OK)
}

async fn handle_p2p_push(
    State(st): State<Arc<WebState>>,
    Json(body): Json<P2pPush>,
) -> Result<StatusCode, StatusCode> {
    let link = st
        .db
        .get_p2p(&body.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if link.token != body.token {
        return Err(StatusCode::FORBIDDEN);
    }
    for msg in body.messages {
        apply_synced(&st, &body.channel, msg).await;
    }
    Ok(StatusCode::OK)
}

#[derive(Deserialize)]
struct P2pPullQuery {
    channel: String,
    token: String,
    #[serde(default)]
    thread: String,
}

async fn handle_p2p_pull(
    State(st): State<Arc<WebState>>,
    Query(q): Query<P2pPullQuery>,
) -> Result<Json<Vec<ShareMsg>>, StatusCode> {
    let link = st
        .db
        .get_p2p(&q.channel)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if link.token != q.token {
        return Err(StatusCode::FORBIDDEN);
    }
    let thread = if q.thread.is_empty() {
        "main"
    } else {
        &q.thread
    };
    let rows = st
        .db
        .load_sync(&q.channel, thread, 400)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        rows.into_iter()
            .map(|row| ShareMsg {
                thread_id: row.message.thread_id,
                seq: row.message.seq,
                author: row.message.author,
                content: row.message.content,
                created_at_ms: row.message.created_at_ms,
                deleted: row.deleted,
                edited_at_ms: row.edited_at_ms,
            })
            .collect(),
    ))
}

fn local_http_base(st: &WebState) -> String {
    let port = st.cfg.node.http_addr.rsplit(':').next().unwrap_or("8080");
    if let Ok(socket) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("8.8.8.8:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                if let std::net::IpAddr::V4(ip) = addr.ip() {
                    if !ip.is_loopback() {
                        return format!("http://{ip}:{port}");
                    }
                }
            }
        }
    }
    format!("http://127.0.0.1:{port}")
}

async fn pull_p2p(link: &crate::storage::P2pLink, thread: &str) -> Option<Vec<ShareMsg>> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .ok()?;
    client
        .get(format!(
            "{}/api/p2p/pull",
            link.peer_base.trim_end_matches('/')
        ))
        .query(&[
            ("channel", link.channel.as_str()),
            ("token", link.token.as_str()),
            ("thread", thread),
        ])
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()
}

async fn push_one(
    link: &crate::storage::P2pLink,
    msg: &SessionMessage,
    deleted: bool,
    edited_at_ms: i64,
) {
    let client = match reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
    {
        Ok(client) => client,
        Err(_) => return,
    };
    let payload = P2pPushBody {
        token: link.token.clone(),
        channel: link.channel.clone(),
        messages: vec![ShareMsg {
            thread_id: msg.thread_id.clone(),
            seq: msg.seq,
            author: msg.author.clone(),
            content: msg.content.clone(),
            created_at_ms: msg.created_at_ms,
            deleted,
            edited_at_ms,
        }],
    };
    let _ = client
        .post(format!(
            "{}/api/p2p/push",
            link.peer_base.trim_end_matches('/')
        ))
        .json(&payload)
        .send()
        .await;
}

#[derive(Serialize)]
struct P2pPushBody {
    token: String,
    channel: String,
    messages: Vec<ShareMsg>,
}

#[derive(Deserialize)]
struct InviteReq {
    #[serde(default)]
    name: String,
    #[serde(default)]
    scope: String,
    #[serde(default)]
    ttl_secs: u64,
}

#[derive(Deserialize)]
struct ClaimReq {
    invite: String,
    #[serde(default)]
    pubkey: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct RevokeReq {
    actor_id: String,
}

async fn handle_actor_invite(
    State(st): State<Arc<WebState>>,
    Json(body): Json<InviteReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let code = crate::actor::fresh_invite();
    let scopes = crate::actor::parse_scopes(&body.scope);
    let ttl = if body.ttl_secs == 0 {
        600
    } else {
        body.ttl_secs.min(3600)
    };
    let name = if body.name.trim().is_empty() {
        "device".into()
    } else {
        body.name.trim().to_string()
    };
    st.db
        .put_actor_invite(
            &crate::actor::invite_hash(&code),
            &name,
            &scopes,
            now_ms() + (ttl as i64) * 1000,
        )
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "invite": code,
        "claim": "/api/gate/claim",
        "name": name,
        "scope": scopes,
        "ttl_secs": ttl
    })))
}

async fn handle_actor_claim(
    State(st): State<Arc<WebState>>,
    Json(body): Json<ClaimReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Some((invite_name, scopes)) = st
        .db
        .take_invite(&crate::actor::invite_hash(body.invite.trim()), now_ms())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::FORBIDDEN);
    };
    let pubkey = body.pubkey.trim().to_string();
    if !crate::actor::pubkey_ok(&pubkey) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let actor_id = crate::actor::actor_id_for(&pubkey);
    let name = if body.name.trim().is_empty() {
        invite_name
    } else {
        body.name.trim().to_string()
    };
    let row = crate::actor::ActorRow {
        actor_id: actor_id.clone(),
        pubkey: pubkey.clone(),
        display_name: name.clone(),
        added_by_sig: String::new(),
        scopes: scopes.clone(),
        revoked: false,
    };
    st.db
        .upsert_actor(&row)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(serde_json::json!({
        "actor_id": actor_id,
        "pubkey": pubkey,
        "name": name,
        "scope": scopes
    })))
}

async fn handle_actor_get(
    State(st): State<Arc<WebState>>,
    AxumPath(actor_id): AxumPath<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Some(row) = st
        .db
        .get_actor(actor_id.trim())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    Ok(Json(serde_json::json!({
        "actor_id": row.actor_id,
        "pubkey": row.pubkey,
        "display_name": row.display_name,
        "scopes": row.scopes,
        "revoked": row.revoked
    })))
}

async fn handle_actor_revoke(
    State(st): State<Arc<WebState>>,
    Json(body): Json<RevokeReq>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let Some(mut row) = st
        .db
        .get_actor(body.actor_id.trim())
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Err(StatusCode::NOT_FOUND);
    };
    row.revoked = true;
    st.db
        .upsert_actor(&row)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        serde_json::json!({ "ok": true, "actor_id": row.actor_id }),
    ))
}

fn used_or_model(used: &str, model: &str) -> String {
    if used.trim().is_empty() || used == "error" {
        model.to_string()
    } else {
        used.to_string()
    }
}

fn caller_actor_id(st: &WebState, headers: &HeaderMap, body: &[u8]) -> Result<String, StatusCode> {
    let actor = headers
        .get("x-xmesh-actor")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !actor.trim().is_empty() {
        return Ok(actor.to_string());
    }
    let node = headers
        .get("x-xmesh-node")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if !node.is_empty() && node != st.cfg.node.id {
        authorize(st, headers, body)?;
        return Ok(node.to_string());
    }
    Ok(st.cfg.node.id.clone())
}

async fn proxy_coordinator(
    st: &WebState,
    headers: &HeaderMap,
    method: reqwest::Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<Response, StatusCode> {
    let coordinator = resolved_coordinator(st).await;
    let Some(base) = coordinator_http(st, &coordinator).await else {
        return Err(StatusCode::BAD_GATEWAY);
    };
    let url = format!("{}{path}", base.trim_end_matches('/'));
    let client = hub_client(&st.cfg, 20);
    let payload = body.clone().unwrap_or_default();
    let ts = now_ms();
    let mut req = client
        .request(method, url)
        .header("x-xmesh-node", &st.cfg.node.id);
    if let Some(bytes) = body {
        req = req.header("content-type", "application/json").body(bytes);
    }
    if let Some(key) = &st.node_key {
        let sig = crate::identity::sign(key, &st.cfg.node.id, ts, &payload);
        req = req
            .header("x-xmesh-ts", ts.to_string())
            .header("x-xmesh-sig", sig);
    }
    for name in [
        "x-xmesh-actor",
        "x-xmesh-actor-ts",
        "x-xmesh-actor-nonce",
        "x-xmesh-actor-sig",
    ] {
        if let Some(value) = headers.get(name) {
            req = req.header(name, value);
        }
    }
    let resp = req.send().await.map_err(|_| StatusCode::BAD_GATEWAY)?;
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let bytes = resp.bytes().await.unwrap_or_default();
    Ok((status, bytes).into_response())
}

fn merge_usage_groups(
    groups: &mut HashMap<String, crate::usage::UsageGroup>,
    extra: &[crate::usage::UsageGroup],
) {
    for row in extra {
        let entry = groups
            .entry(row.key.clone())
            .or_insert(crate::usage::UsageGroup {
                key: row.key.clone(),
                ..crate::usage::UsageGroup::default()
            });
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(row.prompt_tokens);
        entry.cached_prefill_tokens = entry
            .cached_prefill_tokens
            .saturating_add(row.cached_prefill_tokens);
        entry.completion_tokens = entry
            .completion_tokens
            .saturating_add(row.completion_tokens);
        entry.total_tokens = entry.total_tokens.saturating_add(row.total_tokens);
        entry.estimated_events = entry.estimated_events.saturating_add(row.estimated_events);
        entry.exact_events = entry.exact_events.saturating_add(row.exact_events);
        entry.cost_usd_micros = entry.cost_usd_micros.saturating_add(row.cost_usd_micros);
    }
}

async fn on_coordinator(st: &WebState) -> bool {
    let coordinator = resolved_coordinator(st).await;
    coordinator.is_empty() || coordinator == st.cfg.node.id
}

#[derive(Deserialize)]
struct UsageQuery {
    #[serde(default = "default_usage_window")]
    window: String,
    #[serde(default = "default_usage_group")]
    group_by: String,
}

fn default_usage_window() -> String {
    "24h".into()
}

fn default_usage_group() -> String {
    "model".into()
}

async fn handle_usage(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(query): Query<UsageQuery>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let actor = caller_actor_id(&st, &headers, &[])?;
    let now = crate::usage::now_utc();
    let from = match query.window.as_str() {
        "7d" => now.saturating_sub(7 * 86400),
        "30d" => now.saturating_sub(30 * 86400),
        _ => now.saturating_sub(86400),
    };
    let rows = st
        .db
        .list_usage_events(&actor, from)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut groups: HashMap<String, crate::usage::UsageGroup> = HashMap::new();
    for row in rows {
        let key = match query.group_by.as_str() {
            "project" => row.project.clone(),
            "actor" => row.actor_id.clone(),
            "seat" => row.seat.clone(),
            "thread" => format!("{}:{}", row.channel_id, row.thread_id),
            _ => format!("{}/{}", row.backend, row.model),
        };
        let entry = groups
            .entry(key.clone())
            .or_insert(crate::usage::UsageGroup {
                key,
                ..crate::usage::UsageGroup::default()
            });
        entry.prompt_tokens = entry.prompt_tokens.saturating_add(row.prompt_tokens);
        entry.cached_prefill_tokens = entry
            .cached_prefill_tokens
            .saturating_add(row.cached_prefill_tokens);
        entry.completion_tokens = entry
            .completion_tokens
            .saturating_add(row.completion_tokens);
        entry.total_tokens = entry.total_tokens.saturating_add(row.total_tokens);
        entry.cost_usd_micros = entry.cost_usd_micros.saturating_add(row.cost_usd_micros);
        if row.is_estimated {
            entry.estimated_events = entry.estimated_events.saturating_add(1);
        } else {
            entry.exact_events = entry.exact_events.saturating_add(1);
        }
    }
    if !on_coordinator(&st).await {
        let path = format!(
            "/api/usage?window={}&group_by={}",
            query.window, query.group_by
        );
        if let Ok(resp) = proxy_coordinator(&st, &headers, reqwest::Method::GET, &path, None).await
        {
            if resp.status().is_success() {
                if let Ok(bytes) = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await {
                    if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                        if let Some(extra) = value.get("groups").cloned() {
                            if let Ok(rows) =
                                serde_json::from_value::<Vec<crate::usage::UsageGroup>>(extra)
                            {
                                merge_usage_groups(&mut groups, &rows);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(Json(serde_json::json!({
        "actor_id": actor,
        "window": query.window,
        "group_by": query.group_by,
        "dropped": st.usage.dropped(),
        "groups": groups.into_values().collect::<Vec<_>>(),
    })))
}

async fn handle_cron_list(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
) -> Result<Response, StatusCode> {
    if !on_coordinator(&st).await {
        return proxy_coordinator(
            &st,
            &headers,
            reqwest::Method::GET,
            "/api/cron/schedules",
            None,
        )
        .await;
    }
    let actor = caller_actor_id(&st, &headers, &[])?;
    let rows = st
        .db
        .list_cron_schedules(Some(&actor))
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(rows).into_response())
}

async fn handle_cron_upsert(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, StatusCode> {
    if !on_coordinator(&st).await {
        return proxy_coordinator(
            &st,
            &headers,
            reqwest::Method::POST,
            "/api/cron/schedules",
            Some(body.to_vec()),
        )
        .await;
    }
    let parsed: crate::cron::ScheduleBody =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if let Some(seat) = parsed.seat.as_deref() {
        if !seat.trim().is_empty() && !crate::cron::valid_seat(seat) {
            return Err(StatusCode::BAD_REQUEST);
        }
    }
    let visibility = channel_visibility(&st, &parsed.channel_id).await;
    if visibility != "public" && visibility != "shared" {
        return Err(StatusCode::BAD_REQUEST);
    }
    crate::cron::validate_expr(&parsed.cron_expr).map_err(|_| StatusCode::BAD_REQUEST)?;
    let actor = caller_actor_id(&st, &headers, &body)?;
    let body = parsed;
    let now = crate::usage::now_utc();
    let schedule_id = if body.schedule_id.trim().is_empty() {
        crate::usage::fresh_id()
    } else {
        if let Ok(Some(existing)) = st.db.get_cron_schedule(&body.schedule_id).await {
            if existing.actor_id != actor {
                return Err(StatusCode::FORBIDDEN);
            }
        }
        body.schedule_id.clone()
    };
    let created = st
        .db
        .get_cron_schedule(&schedule_id)
        .await
        .ok()
        .flatten()
        .map(|row| row.created_at_utc)
        .unwrap_or(now);
    let row = crate::cron::CronSchedule {
        schedule_id,
        actor_id: actor,
        channel_id: body.channel_id,
        seat: body.seat.filter(|seat| !seat.trim().is_empty()),
        cron_expr: body.cron_expr,
        prompt_text: body.prompt_text,
        require_quiet: body.require_quiet,
        enabled: body.enabled,
        created_at_utc: created,
        updated_at_utc: now,
    };
    st.db
        .upsert_cron_schedule(&row)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if let Ok(all) = st.db.list_cron_schedules(None).await {
        let _ = crate::cron::rewrite_managed(&all);
    }
    Ok(Json(row).into_response())
}

async fn handle_cron_delete(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Result<Response, StatusCode> {
    if !on_coordinator(&st).await {
        return proxy_coordinator(
            &st,
            &headers,
            reqwest::Method::DELETE,
            &format!("/api/cron/schedules/{id}"),
            None,
        )
        .await;
    }
    let actor = caller_actor_id(&st, &headers, &[])?;
    let removed = st
        .db
        .delete_cron_schedule(&id, &actor)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    if !removed {
        return Err(StatusCode::NOT_FOUND);
    }
    if let Ok(all) = st.db.list_cron_schedules(None).await {
        let _ = crate::cron::rewrite_managed(&all);
    }
    Ok(Json(serde_json::json!({ "ok": true })).into_response())
}

async fn handle_cron_tick(
    State(st): State<Arc<WebState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let node = headers
        .get("x-xmesh-node")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if node == st.cfg.node.id {
        if let Some(key) = &st.node_key {
            let ts = headers
                .get("x-xmesh-ts")
                .and_then(|value| value.to_str().ok())
                .and_then(|text| text.parse().ok())
                .unwrap_or(0);
            let sig = headers
                .get("x-xmesh-sig")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("");
            if !crate::identity::verify(key, node, ts, &body, sig) {
                return Err(StatusCode::FORBIDDEN);
            }
        }
    } else {
        authorize(&st, &headers, &body)?;
    }
    let tick: crate::cron::TickBody =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    if !on_coordinator(&st).await {
        return Err(StatusCode::BAD_GATEWAY);
    }
    if let Ok(Some(existing)) = st.db.get_cron_run(&tick.schedule_id, &tick.slot).await {
        return Ok(Json(serde_json::json!({
            "ok": true,
            "duplicate": true,
            "status": existing.status,
            "thread_id": existing.thread_id,
        })));
    }
    let Some(schedule) = st
        .db
        .get_cron_schedule(&tick.schedule_id)
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
    else {
        return Ok(Json(serde_json::json!({ "ok": true, "status": "error" })));
    };
    let now = crate::usage::now_utc();
    let mut status = "dispatched";
    if !schedule.enabled {
        status = "disabled";
    } else if schedule.require_quiet {
        let board = collect_board(&st).await;
        let closed = st
            .idle
            .fail_closed
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let quiet = crate::idle::mesh_quiet(
            st.flights.active().len() as u32,
            st.local_inflight.load(Ordering::Relaxed),
            &board,
            now_ms(),
            st.cfg.idle_jobs.idle_threshold_secs,
            &closed,
            st.idle.registry_loaded.load(Ordering::SeqCst),
            st.idle.persist_fault_latched.load(Ordering::SeqCst),
        );
        if !quiet {
            status = "skipped_busy";
        }
    }
    if !crate::cron::valid_status(status) {
        status = "error";
    }
    let mut run = crate::cron::CronRun {
        schedule_id: tick.schedule_id,
        slot: tick.slot,
        status: status.into(),
        thread_id: None,
        executed_at_utc: now,
    };
    let inserted = st.db.insert_cron_run(&run).await.unwrap_or(false);
    if !inserted {
        let existing = st
            .db
            .get_cron_run(&run.schedule_id, &run.slot)
            .await
            .ok()
            .flatten();
        return Ok(Json(serde_json::json!({
            "ok": true,
            "duplicate": true,
            "status": existing.as_ref().map(|row| row.status.clone()).unwrap_or_else(|| "duplicate".into()),
            "thread_id": existing.and_then(|row| row.thread_id),
        })));
    }
    if status == "dispatched" {
        match dispatch_cron_chat(&st, &schedule).await {
            Ok(thread) => run.thread_id = Some(thread),
            Err(_) => run.status = "error".into(),
        }
        let _ = st.db.update_cron_run(&run).await;
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "duplicate": false,
        "status": run.status,
        "thread_id": run.thread_id,
    })))
}

async fn dispatch_cron_chat(
    st: &Arc<WebState>,
    schedule: &crate::cron::CronSchedule,
) -> Result<String, StatusCode> {
    let existing = st
        .db
        .list_threads(&schedule.channel_id)
        .await
        .unwrap_or_default();
    let mut thread = String::new();
    for n in 1..500 {
        let candidate = format!("c{n}");
        if !existing.iter().any(|have| have == &candidate) {
            thread = candidate;
            break;
        }
    }
    if thread.is_empty() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let _ = st
        .db
        .set_thread_visibility(&schedule.channel_id, &thread, "inherit")
        .await;
    let choices = st.models.model_choices().await;
    let (model, pipeline, roles_graph) = if let Some(seat) = schedule.seat.as_deref() {
        let role = crate::roles::parse_role(seat).unwrap_or(crate::roles::Role::Coder);
        let picked = choices
            .iter()
            .find(|choice| crate::roles::infer_role(&choice.id) == role)
            .map(|choice| choice.id.clone())
            .or_else(|| choices.first().map(|choice| choice.id.clone()));
        let models = picked.clone().into_iter().collect::<Vec<_>>();
        (
            picked,
            Some(crate::roles::RoleGraph {
                name: format!("cron-{seat}"),
                rounds: 1,
                steps: vec![crate::roles::GraphStep {
                    role: seat.to_string(),
                    models,
                }],
            }),
            true,
        )
    } else {
        (None, None, false)
    };
    let req = ChatReq {
        channel: schedule.channel_id.clone(),
        thread: thread.clone(),
        prompt: schedule.prompt_text.clone(),
        model,
        models: Vec::new(),
        attachments: Vec::new(),
        rerun: false,
        debate: false,
        agentic: true,
        prompt_override: String::new(),
        think: None,
        reasoning_effort: None,
        roles_graph,
        pipeline,
        tools: true,
        owner: String::new(),
    };
    let _ = handle_persistent_chat(State(st.clone()), HeaderMap::new(), Json(req)).await?;
    Ok(thread)
}

#[cfg(test)]
mod tests {
    use super::stored_model;

    #[test]
    fn a_failed_call_keeps_the_model_that_was_asked() {
        assert_eq!(
            stored_model("huge/mesh-coder-7b", "error"),
            "huge/mesh-coder-7b"
        );
        assert_eq!(stored_model("huge/mesh-coder-7b", ""), "huge/mesh-coder-7b");
        assert_eq!(
            stored_model("huge/mesh-coder-7b", "huge/mesh-coder-7b"),
            "huge/mesh-coder-7b"
        );
        assert_eq!(
            stored_model("creative/hermes-agent", "hermes/hermes-agent"),
            "creative/hermes-agent"
        );
        assert_eq!(
            stored_model("zenbook-ux582l/hermes-agent", "hermes/hermes-agent"),
            "zenbook-ux582l/hermes-agent"
        );
    }

    #[test]
    fn a_hermes_reply_is_found_under_the_provider_id_or_the_node_id() {
        let rows = [crate::storage::pb::SessionMessage {
            channel_id: "free/demo".into(),
            thread_id: "main".into(),
            seq: 3,
            author: "hermes/hermes-agent".into(),
            content: "pong".into(),
            created_at_ms: 0,
        }];
        let found = super::latest_reply(&rows, "creative/hermes-agent").unwrap();
        assert_eq!(found.seq, 3);
    }

    #[test]
    fn the_role_graph_panel_can_minimize_and_restore() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("id=\"graphMinBtn\""));
        assert!(page.contains("function toggleGraphMin()"));
        assert!(page.contains("Restore"));
        assert!(page.contains("#graphBox.min #graphBody"));
        assert!(!page.contains("is in more than one role"));
        assert!(page.contains("id=\"toolsToggle\""));
        assert!(page.contains("id=\"toolsWrap\""));
        assert!(page.contains("function paintToolsToggle()"));
    }

    #[test]
    fn the_inspector_can_resize_detach_and_reject() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("id=\"inspectorBox\""));
        assert!(page.contains("id=\"diffView\""));
        assert!(page.contains("id=\"btnApprove\""));
        assert!(page.contains("id=\"btnReject\""));
        assert!(page.contains("id=\"rejectReason\""));
        assert!(page.contains("function toggleInspectorFloat()"));
        assert!(page.contains("function rejectTask()"));
        assert!(page.contains("function attachInspector()"));
        assert!(page.contains("id=\"inspectorPinBtn\""));
        assert!(page.contains("function persistDeploy("));
        assert!(page.contains("function openPatchReview()"));
        assert!(!page.contains("inspectorPlaceholder"));
        assert!(!page.contains("Inspector is detached"));
    }

    #[test]
    fn usage_and_schedules_are_on_the_page() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("onclick=\"showUsage()\""));
        assert!(page.contains("onclick=\"showSchedules()\""));
        assert!(page.contains("async function showUsage()"));
        assert!(page.contains("async function showSchedules()"));
        assert!(page.contains("/api/usage?window="));
        assert!(page.contains("/api/cron/schedules"));
        assert!(page.contains("require quiet mesh"));
        assert!(page.contains("id=\"statsWin\""));
        assert!(page.contains("id=\"usageWin\""));
        assert!(page.contains("id=\"schedWin\""));
        assert!(page.contains("function closeFloat("));
        assert!(page.contains("function initFloatWins("));
        assert!(page.contains("id=\"statsGroup\""));
        assert!(page.contains("resize:both"));
    }

    #[test]
    fn the_status_bar_and_chat_switch_keep_a_live_reply() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("id=\"statusBar\""));
        assert!(page.contains("id=\"shell\""));
        assert!(page.contains("width:100%"));
        let shell_end = page
            .find("</div>\n<div id=\"statusBar\"")
            .expect("status bar follows the shell");
        let main_end = page.find("</main>").expect("main");
        assert!(main_end < shell_end);
        assert!(page.contains("function paintStatus("));
        assert!(page.contains("/api/pulse"));
        assert!(page.contains("const live = !!chat.awaiting;"));
        assert!(page.contains("chat.updated_ms || data.now_ms || Date.now()"));
        assert!(page.contains("function cardKey("));
        assert!(page.contains("model + '#' + liveRound"));
        assert!(page.contains("function stripThink("));
        assert!(page.contains("function takeThink("));
        assert!(page.contains("meta.thought"));
        assert!(page.contains("(m.thought || '').length"));
        assert!(page.contains("coordinator:"));
        assert!(page.contains("coordinator_hardware"));
        assert!(page.contains("statusLine"));
        assert!(page.contains("id=\"steerHint\""));
        assert!(page.contains("function scheduleSteerSuggest("));
        assert!(page.contains("`[${model}]"));
        assert!(page.contains("function addStep("));
        assert!(page.contains("function removeStep("));
        assert!(page.contains("subagent.completed"));
        let set_ch = page.split("async function setCh").nth(1).unwrap_or("");
        let open = page.split("async function openThread").nth(1).unwrap_or("");
        assert!(set_ch.find("parkLive()").unwrap() < set_ch.find("log.innerHTML").unwrap());
        assert!(open.find("parkLive()").unwrap() < open.find("log.innerHTML").unwrap());
    }

    #[test]
    fn a_public_node_chat_delegates_and_a_private_thread_does_not() {
        assert!(super::should_delegate(
            false,
            Some("http://hub.example:8080"),
            true,
            false
        ));
        assert!(!super::should_delegate(
            false,
            Some("http://hub.example:8080"),
            true,
            true
        ));
        assert!(!super::should_delegate(
            false,
            Some("http://hub.example:8080"),
            false,
            false
        ));
        assert!(!super::should_delegate(true, None, true, false));
        assert!(!super::should_delegate(
            true,
            Some("http://hub.example:8080"),
            true,
            false
        ));
    }

    #[test]
    fn empty_reply_stop_keeps_thought_and_duration() {
        let stop = super::reply_stop(&super::StopFacts {
            model: "creative/mesh-reason:latest",
            failed: true,
            cancelled: false,
            lookup_stopped: false,
            tool_rounds: 0,
            visible: "",
            thought: "the architect (me) should",
            error: "mesh-reason:latest returned an empty reply",
            lookups: "",
            duration_ms: 748_000,
            idle_timeout_s: 300,
            prompt_tokens: 1200,
            completion_tokens: 800,
        });
        assert_eq!(stop["reason"], "empty_visible");
        let detail = stop["detail"].as_str().unwrap();
        assert!(detail.contains("no visible text"));
        assert!(detail.contains("748000"));
        assert!(detail.contains("the architect (me) should"));
        assert!(detail.contains("Idle timeout is 300s"));
    }

    #[test]
    fn tool_trace_only_stop_names_the_lookups() {
        let lookups = "tree abc\n\n### read @fermion/neutrino-2\nno source\n";
        let visible = super::tool_trace(lookups);
        let stop = super::reply_stop(&super::StopFacts {
            model: "fermion/neutrino-2",
            failed: false,
            cancelled: false,
            lookup_stopped: false,
            tool_rounds: 2,
            visible: &visible,
            thought: "Let me read pipeline.py and app.py",
            error: "",
            lookups,
            duration_ms: 109_000,
            idle_timeout_s: 300,
            prompt_tokens: 0,
            completion_tokens: 0,
        });
        assert_eq!(stop["reason"], "tool_trace_only");
        let detail = stop["detail"].as_str().unwrap();
        assert!(detail.contains("2 tool rounds"));
        assert!(detail.contains("only the tool trace"));
    }

    #[test]
    fn native_tool_results_skip_the_tree_line_and_keep_lookup_order() {
        let pages = "tree 9c977edb2f22037dfdb8dee101528a9b8492959e\n\n### text split_once\nsrc/web_ui.rs:1: split_once\n\n### text is_char_boundary\nsrc/utf8.rs:4: is_char_boundary\n";
        let (tree, bodies) = super::native_tool_bodies(pages);
        assert_eq!(
            tree.as_deref(),
            Some("9c977edb2f22037dfdb8dee101528a9b8492959e")
        );
        assert_eq!(bodies.len(), 2);
        assert!(bodies
            .first()
            .is_some_and(|body| body.contains("split_once")));
        assert!(bodies
            .get(1)
            .is_some_and(|body| body.contains("is_char_boundary")));
        assert!(!bodies.iter().any(|body| body.starts_with("tree ")));
        let first = super::native_tool_result(tree.as_deref(), bodies.first().map(String::as_str));
        let second = super::native_tool_result(tree.as_deref(), bodies.get(1).map(String::as_str));
        assert!(first.starts_with("tree 9c977edb2f22037dfdb8dee101528a9b8492959e\n"));
        assert!(first.contains("### text split_once"));
        assert!(second.contains("### text is_char_boundary"));
        assert_eq!(
            super::native_tool_result(tree.as_deref(), None),
            "tree 9c977edb2f22037dfdb8dee101528a9b8492959e\ntool result missing"
        );
    }

    #[test]
    fn lookup_pages_keep_exec_stdout_and_ignore_ledger_stubs() {
        let fresh = "tree HEAD\n\n### exec uname -a\nexit 0\nLinux board\n";
        let stub =
            "tree HEAD\n\n### exec uname -a\nalready read in this turn, hash abc, lines 0-0\n";
        assert!(super::lookup_pages_have_fresh_body(fresh));
        assert!(!super::lookup_pages_have_fresh_body(stub));
    }

    #[test]
    fn chat_search_status_notice_and_owner_are_on_the_page() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("id=\"chatHead\""));
        assert!(page.contains("id=\"chatHeadRow\""));
        assert!(page.contains("id=\"searchBar\""));
        let head = page.split("id=\"chatHead\"").nth(1).unwrap_or("");
        assert!(head.find("id=\"modelSelect\"").unwrap() < head.find("id=\"searchBar\"").unwrap());
        assert!(page.contains("id=\"chatSearch\""));
        assert!(page.contains("id=\"chatSearchBtn\""));
        assert!(page.contains("id=\"chatSearchPrivate\""));
        assert!(page.contains("id=\"chatSearchSpin\""));
        assert!(page.contains("function startChatSearch("));
        assert!(page.contains("function cancelChatSearch("));
        assert!(page.contains("/api/chat-search"));
        assert!(page.contains("function replyStatus("));
        assert!(page.contains("replydot"));
        assert!(page.contains("owner:"));
        assert!(page.contains("who === 'notice'"));
        assert!(page.contains("[status]"));
    }

    #[test]
    fn a_pinned_channel_row_shows_the_unpin_icon() {
        let page = include_str!("../assets/index.html");
        assert!(page.contains("if (c.pinned)"));
        assert!(page.contains("unpin.className = 'unpin'"));
        assert!(page.contains("<use href=\"#i-unpin\"></use>"));
        assert!(page.contains("pref({pinned: false})"));
        assert!(page.contains("[c.pinned ? 'Unpin' : 'Pin', () => pref({pinned: !c.pinned})]"));
    }

    #[test]
    fn a_private_debate_journal_does_not_reuse_a_hub_sequence() {
        let src = include_str!("web_ui.rs");
        assert!(
            src.contains(
                "let sync_hub = (visibility == \"public\" || visibility == \"shared\") && !private_thread;"
            )
        );
        assert!(src.contains("async fn copy_hub_seq("));
        assert!(src.contains("return Err(StatusCode::FORBIDDEN);"));
        assert!(!src.contains(
            "sync_hub: true,\n        };\n        if matches!(st.cfg.node.mode, NodeMode::Master)"
        ));
    }
}
